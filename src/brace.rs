//! Brace expansion, as in bash: `a{b,c}d` is `abd acd`, `{1..5}` is
//! `1 2 3 4 5`, `{a..e..2}` is `a c e`.
//!
//! It needs no variable values, so the parser does it on each word's lexed
//! text, leaving quotes and expansions alone.

use std::fmt::Write as _;

use crate::lexer::{QUOTE_END, QUOTE_START, Scanner};

/// The most words, and bytes in them, one word may expand to. Brace
/// expansion grows as the product of a word's brace expressions, so a short
/// word could otherwise exhaust memory.
const MAX_WORDS: usize = 1 << 20;
const MAX_BYTES: usize = 64 << 20;

/// The words that brace expansion makes of lexed word `raw`: `raw` itself
/// when it has no brace expression. `None` when there would be too many.
#[must_use]
pub fn expand(raw: &str) -> Option<Vec<String>> {
    let pairs = brace_pairs(raw);
    let parts = parse(raw, 0, raw.len(), &mut pairs.as_slice())?;
    // Counted first: a word past the limits is refused without the work.
    let size = size(&parts);
    if size.words > MAX_WORDS || size.bytes > MAX_BYTES {
        return None;
    }
    let mut out = Vec::with_capacity(size.words);
    emit(&parts, None, &mut String::new(), &mut out)?;
    Some(out)
}

/// Whether lexed word `raw` has a brace expression, which [`expand`] makes
/// other words of.
#[must_use]
pub fn expands(raw: &str) -> bool {
    let pairs = brace_pairs(raw);
    (0..pairs.len()).any(|i| !pairs[i].commas.is_empty() || sequence(raw, &pairs[i..]).is_some())
}

/// A piece of a word, which stands for one or more texts.
enum Part<'a> {
    Text(&'a str),
    /// `{x,y}`: what each item, itself in parts, stands for.
    Items(Vec<Vec<Self>>),
    Sequence(Sequence),
}

/// How much parts expand to, in all.
#[derive(Clone, Copy)]
struct Size {
    words: usize,
    bytes: usize,
}

/// Parses `raw[from..to]`, taking the brace pairs in it off `pairs`. `None`
/// if it is nested too deep.
fn parse<'a>(raw: &'a str, from: usize, to: usize, pairs: &mut &[Pair]) -> Option<Vec<Part<'a>>> {
    if crate::sys::stack_exhausted() {
        return None;
    }
    let mut parts = Vec::new();
    let mut done = from;
    while let Some((pair, rest)) = pairs.split_first()
        && pair.open < to
    {
        let part = if pair.commas.is_empty() {
            sequence(raw, pairs).map(Part::Sequence)
        } else {
            Some(Part::Items(Vec::with_capacity(pair.commas.len() + 1)))
        };
        *pairs = rest;
        // One that does not expand may still hold one that does.
        let Some(mut part) = part else { continue };
        if let Part::Items(items) = &mut part {
            let mut start = pair.open + 1;
            for &end in pair.commas.iter().chain([&pair.close]) {
                items.push(parse(raw, start, end, pairs)?);
                start = end + 1;
            }
        }
        if done < pair.open {
            parts.push(Part::Text(&raw[done..pair.open]));
        }
        parts.push(part);
        done = pair.close + 1;
    }
    if done < to {
        parts.push(Part::Text(&raw[done..to]));
    }
    Some(parts)
}

/// The size of every combination of what `parts` stand for.
fn size(parts: &[Part<'_>]) -> Size {
    let one = Size { words: 1, bytes: 0 };
    parts.iter().fold(one, |before, part| {
        let this = match part {
            Part::Text(text) => Size {
                words: 1,
                bytes: text.len(),
            },
            Part::Sequence(sequence) => sequence.size(),
            Part::Items(items) => items.iter().fold(Size { words: 0, bytes: 0 }, |sum, item| {
                let item = size(item);
                Size {
                    words: sum.words.saturating_add(item.words),
                    bytes: sum.bytes.saturating_add(item.bytes),
                }
            }),
        };
        Size {
            words: before.words.saturating_mul(this.words),
            bytes: (before.bytes.saturating_mul(this.words))
                .saturating_add(this.bytes.saturating_mul(before.words)),
        }
    })
}

/// The parts that follow an item, once it ends.
struct Rest<'a> {
    parts: &'a [Part<'a>],
    next: Option<&'a Self>,
}

/// Adds to `out` every word that starts with `word` and goes on with
/// `parts`, then `rest`. `None` if there are too many parts for the stack.
fn emit(
    parts: &[Part<'_>],
    rest: Option<&Rest<'_>>,
    word: &mut String,
    out: &mut Vec<String>,
) -> Option<()> {
    if crate::sys::stack_exhausted() {
        return None;
    }
    let Some((part, after)) = parts.split_first() else {
        if let Some(rest) = rest {
            return emit(rest.parts, rest.next, word, out);
        }
        out.push(word.as_str().to_owned());
        return Some(());
    };
    let len = word.len();
    match part {
        Part::Text(text) => {
            word.push_str(text);
            emit(after, rest, word, out)?;
            word.truncate(len);
        }
        Part::Sequence(sequence) => {
            for n in sequence.values() {
                sequence.write(n, word);
                emit(after, rest, word, out)?;
                word.truncate(len);
            }
        }
        Part::Items(items) => {
            let rest = Rest {
                parts: after,
                next: rest,
            };
            for item in items {
                emit(item, Some(&rest), word, out)?;
            }
        }
    }
    Some(())
}

/// An unquoted `{`, the `}` that closes it, and the unquoted commas between
/// them that are in no braces of their own.
struct Pair {
    open: usize,
    close: usize,
    commas: Vec<usize>,
}

/// The brace pairs of `raw`, in order of their `{`, found in one pass.
fn brace_pairs(raw: &str) -> Vec<Pair> {
    let bytes = raw.as_bytes();
    let mut pairs = Vec::new();
    let mut open: Vec<(usize, Vec<usize>)> = Vec::new();
    let mut scan = Scanner::new(bytes);
    let mut i = 0;
    while i < bytes.len() {
        if let Some(next) = skip_opaque(bytes, &mut scan, i) {
            i = next;
            continue;
        }
        match bytes[i] {
            b'{' => open.push((i, Vec::new())),
            b',' => {
                if let Some((_, commas)) = open.last_mut() {
                    commas.push(i);
                }
            }
            b'}' => {
                if let Some((open, commas)) = open.pop() {
                    pairs.push(Pair {
                        open,
                        close: i,
                        commas,
                    });
                }
            }
            _ => {}
        }
        i += 1;
    }
    pairs.sort_unstable_by_key(|pair| pair.open);
    pairs
}

/// Skips the quoted text or expansion starting at `bytes[i]`, returning
/// the offset just past it, or `None` if nothing starts there.
fn skip_opaque(bytes: &[u8], scan: &mut Scanner<'_>, i: usize) -> Option<usize> {
    let mut j = i;
    match bytes[i] {
        b'\\' => Some((i + 2).min(bytes.len())),
        b if b == QUOTE_START as u8 => {
            while j < bytes.len() && bytes[j] != QUOTE_END as u8 {
                j += 1;
            }
            Some((j + 1).min(bytes.len()))
        }
        b'"' | b'`' => Some(scan.quoted(i, false).unwrap_or(bytes.len())),
        b'$' if matches!(bytes.get(i + 1), Some(b'{' | b'(')) => {
            Some(scan.quoted(i, false).unwrap_or(bytes.len()))
        }
        _ => None,
    }
}

/// `x..y` or `x..y..step`, of integers or of single letters.
struct Sequence {
    first: i64,
    last: i64,
    step: u64,
    letters: bool,
    /// `{01..10}`: how wide a number is, padded with zeros; or 0.
    width: usize,
}

/// The sequence that the first of `pairs`, which are in order, encloses.
fn sequence(raw: &str, pairs: &[Pair]) -> Option<Sequence> {
    let (pair, inside) = pairs.split_first()?;
    // Nothing with braces in it is one: no need to read it, at every level.
    if inside.first().is_some_and(|next| next.open < pair.close) {
        return None;
    }
    let mut parts = raw[pair.open + 1..pair.close].split("..");
    let (from, to) = (parts.next()?, parts.next()?);
    let step = parts.next();
    if parts.next().is_some() {
        return None;
    }
    let step = match step {
        Some(s) => s.parse::<i64>().ok()?.unsigned_abs().max(1),
        None => 1,
    };
    if let (Ok(first), Ok(last)) = (from.parse(), to.parse()) {
        let padded = |s: &str| {
            let digits = s.trim_start_matches('-');
            digits.len() > 1 && digits.starts_with('0')
        };
        let width = if padded(from) || padded(to) {
            from.len().max(to.len())
        } else {
            0
        };
        return Some(Sequence {
            first,
            last,
            step,
            letters: false,
            width,
        });
    }
    Some(Sequence {
        first: single_letter(from)?.into(),
        last: single_letter(to)?.into(),
        step,
        letters: true,
        width: 0,
    })
}

impl Sequence {
    /// How many words it is, and at least how many bytes: exactly, if the
    /// words are not too many.
    fn size(&self) -> Size {
        let steps = self.first.abs_diff(self.last) / self.step;
        let words = usize::try_from(steps).map_or(usize::MAX, |n| n.saturating_add(1));
        let mut bytes = 0;
        if words <= MAX_WORDS {
            let mut text = String::new();
            for n in self.values() {
                text.clear();
                self.write(n, &mut text);
                bytes += text.len();
            }
        }
        Size { words, bytes }
    }

    /// From the first to the last, in whichever direction.
    fn values(&self) -> impl Iterator<Item = i64> {
        let (last, up) = (self.last, self.first <= self.last);
        let step = i64::try_from(self.step).unwrap_or(i64::MAX);
        let mut next = Some(self.first);
        std::iter::from_fn(move || {
            let n = next?;
            next = if up {
                n.checked_add(step).filter(|&m| m <= last)
            } else {
                n.checked_sub(step).filter(|&m| m >= last)
            };
            Some(n)
        })
    }

    fn write(&self, n: i64, word: &mut String) {
        let letter = if self.letters {
            u8::try_from(n).ok()
        } else {
            None
        };
        match letter {
            // Between `Z` and `a` lie `[\]^_` and a backquote: words are lexed
            // again, so the backquote is escaped, and the backslash, which
            // quote removal takes, is the empty word it is in bash.
            Some(b'\\') => word.extend([QUOTE_START, QUOTE_END]),
            Some(b'`') => word.push_str("\\`"),
            Some(c) => word.push(char::from(c)),
            None => {
                let width = self.width;
                // Writing to a string cannot fail.
                let _ = write!(word, "{n:0width$}");
            }
        }
    }
}

const fn single_letter(s: &str) -> Option<u8> {
    match s.as_bytes() {
        [c] if c.is_ascii_alphabetic() => Some(*c),
        _ => None,
    }
}
