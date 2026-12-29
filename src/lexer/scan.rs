//! Finding where a `$(...)`, a `${...}`, a quoted string or a subscript
//! ends, before any of it is parsed.
//!
//! A command substitution holds a whole script, so its end depends on
//! nearly every rule of the lexer: what is quoted, a comment, a
//! here-document or a pattern. Each scan here mirrors the lexer method it
//! names, and has to end where that one would.

use std::borrow::Cow;

use rustc_hash::{FxBuildHasher, FxHashMap};

/// Scans one text, by offsets into it.
pub struct Scanner<'s> {
    s: &'s [u8],
    /// Where each `$(...)` inside another closes, by the offset just past
    /// its `(`. A `$((` can fail as commands, having read on to the end, and
    /// still close early as arithmetic, after which the text is read again:
    /// measuring what is nested there anew each time would be exponential.
    subs: FxHashMap<usize, Option<usize>>,
    /// How many substitutions enclose the text being scanned.
    nesting: usize,
    /// An offset from which no `)` closes an arithmetic expression, so that
    /// none does from before it either, once a scan gets that far.
    arith_unclosed: usize,
}

impl<'s> Scanner<'s> {
    #[must_use]
    pub const fn new(s: &'s [u8]) -> Self {
        Self {
            s,
            subs: FxHashMap::with_hasher(FxBuildHasher),
            nesting: 0,
            arith_unclosed: usize::MAX,
        }
    }

    fn at(&self, i: usize) -> Option<u8> {
        self.s.get(i).copied()
    }

    /// The offset of the `)` closing the `$(...)` or `$((...))` whose text
    /// after the `$(` starts at `from`. An arithmetic expansion is one when
    /// its parentheses end in `))`, read no further than one byte past where
    /// the command substitution would end: counting parentheses only, it
    /// would read on through the text after it.
    pub fn dollar_paren(&mut self, from: usize) -> Option<usize> {
        if let Some(&known) = self.subs.get(&from) {
            return known;
        }
        self.nesting += 1;
        let commands = self.commands(from);
        self.nesting -= 1;
        let arith = if self.at(from) != Some(b'(') {
            None
        } else if let Some(close) = commands {
            arith_end(&self.s[..self.s.len().min(close + 2)], from + 1)
        } else {
            self.arith_end(from + 1)
        };
        let close = arith.map_or(commands, |end| Some(end - 1));
        // One in no other is not read again, and most are in none.
        if self.nesting > 0 {
            self.subs.insert(from, close);
        }
        close
    }

    /// [`arith_end`] on the whole text.
    fn arith_end(&mut self, from: usize) -> Option<usize> {
        let limit = self.arith_unclosed.min(self.s.len());
        if from > limit {
            return arith_end(self.s, from);
        }
        // The `))` may lie across the limit, but not past it.
        let Some(close) = arith_close(&self.s[..limit], from) else {
            self.arith_unclosed = from;
            return None;
        };
        (self.at(close + 1) == Some(b')')).then_some(close + 2)
    }

    /// The offset of the `)` that ends the commands starting at `from`, as
    /// [`Lexer::next_token`](super::Lexer::next_token) reads them.
    fn commands(&mut self, from: usize) -> Option<usize> {
        if crate::sys::stack_exhausted() {
            return None;
        }
        let mut i = from;
        let mut depth = 0usize;
        let mut cases = CaseTracker {
            command_start: true,
            ..CaseTracker::default()
        };
        // Here-documents whose bodies start after the next newline.
        let mut heredocs: Vec<(Vec<u8>, bool)> = Vec::new();
        while let Some(b) = self.at(i) {
            let next = self.at(i + 1);
            match b {
                b' ' | b'\t' | b'\r' => i += 1,
                b'\\' if next == Some(b'\n') => i += 2,
                b'\n' => {
                    i += 1;
                    for (delim, strip_tabs) in std::mem::take(&mut heredocs) {
                        i = heredoc_body_end(self.s, i, &delim, strip_tabs)?;
                    }
                    cases.separator();
                }
                b'#' => i = self.comment_end(i),
                b'<' if self.s[i..].starts_with(b"<<<") => {
                    cases.other();
                    i += 3;
                }
                b'<' if next == Some(b'<') => {
                    let (delim, strip_tabs, end) = heredoc_delimiter(self.s, i + 2);
                    heredocs.push((delim, strip_tabs));
                    cases.other();
                    i = end;
                }
                b'<' | b'>' if next != Some(b'(') => {
                    cases.other();
                    i += if matches!(next, Some(b'>' | b'&' | b'|')) {
                        2
                    } else {
                        1
                    };
                }
                b'&' | b'|' => {
                    let double = next == Some(b);
                    cases.separator();
                    cases.after = if b == b'|' && !double {
                        After::NoTime
                    } else {
                        After::Other
                    };
                    i += 1 + usize::from(double);
                }
                b';' => {
                    let ends_item = matches!(next, Some(b';' | b'&'));
                    i += if self.s[i..].starts_with(b";;&") {
                        3
                    } else {
                        1 + usize::from(ends_item)
                    };
                    cases.semicolon(ends_item);
                }
                b'(' => {
                    if next == Some(b'(')
                        && let Some(end) = self.arith_end(i + 2)
                    {
                        cases.compound();
                        i = end;
                        continue;
                    }
                    if cases.open_paren() {
                        depth += 1;
                    }
                    i += 1;
                }
                b')' => {
                    if cases.close_paren() {
                        if depth == 0 {
                            return Some(i);
                        }
                        depth -= 1;
                    }
                    i += 1;
                }
                _ => {
                    let end = self.word(i, true)?;
                    let text = unjoined(&self.s[i..end]);
                    i = end;
                    if *text == *b"[[" && cases.at_command() {
                        i = self.cond(i)?;
                        cases.compound();
                    } else {
                        cases.word(&text);
                    }
                }
            }
        }
        None
    }

    /// Past the word starting at `start`, as `Lexer::lex_word` reads it.
    fn word(&mut self, start: usize, arrays: bool) -> Option<usize> {
        let mut i = start;
        if matches!(self.at(i), Some(b'<' | b'>')) && self.at(i + 1) == Some(b'(') {
            i = self.dollar_paren(i + 2)? + 1;
        }
        while let Some(b) = self.at(i) {
            match b {
                b'[' if is_name(&unjoined(&self.s[start..i])) && self.is_subscript(i + 1) => {
                    i = self.group(i, b'[', b']')?;
                }
                b'(' => {
                    let text = unjoined(&self.s[start..i]);
                    if arrays && is_array_head(&text) {
                        return self.array_items(i + 1);
                    }
                    if !super::is_extglob_open(&text) {
                        break;
                    }
                    i = self.group(i, b'(', b')')?;
                }
                b if super::ends_word(b) => break,
                b'\\' | b'\'' | b'"' | b'`' | b'$' => i = self.quoted(i, false)?,
                _ => i += 1,
            }
        }
        Some(i.min(self.s.len()))
    }

    /// Past the group opening at `i`, as `Lexer::lex_group` reads it.
    fn group(&mut self, mut i: usize, open: u8, close: u8) -> Option<usize> {
        let mut depth = 0usize;
        while let Some(b) = self.at(i) {
            match b {
                b'\n' if open == b'[' => return Some(i),
                b'\\' | b'\'' | b'"' | b'`' | b'$' => {
                    i = self.quoted(i, false)?;
                    continue;
                }
                b if b == open => depth += 1,
                b if b == close => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(i + 1);
                    }
                }
                _ => {}
            }
            i += 1;
        }
        (open == b'[').then_some(self.s.len())
    }

    /// Past the `)` of the array items starting at `i`, as
    /// `Lexer::lex_array_items` reads them.
    fn array_items(&mut self, mut i: usize) -> Option<usize> {
        loop {
            let b = self.at(i)?;
            let next = self.at(i + 1);
            match b {
                b')' => return Some(i + 1),
                b'\\' if next == Some(b'\n') => i += 2,
                b'#' => i = self.comment_end(i),
                b'<' | b'>' if next == Some(b'(') => i = self.word(i, false)?,
                // Blanks, and what the lexer takes for an error.
                b if super::ends_word(b) => i += 1,
                b'[' if self.is_subscript(i + 1) => {
                    i = self.group(i, b'[', b']')?;
                    i = self.word(i, false)?;
                }
                _ => i = self.word(i, false)?,
            }
        }
    }

    /// Past the `]]` closing the `[[` whose inside starts at `i`, as
    /// [`Lexer::cond_token`](super::Lexer::cond_token) reads it, or at
    /// what cannot be in one.
    fn cond(&mut self, mut i: usize) -> Option<usize> {
        /// What a word would be.
        #[derive(PartialEq)]
        enum Next {
            Operand,
            Operator,
            RightSide,
        }
        let mut expect = Next::Operand;
        let mut depth = 0usize;
        loop {
            let b = self.at(i)?;
            let next = self.at(i + 1);
            match b {
                b' ' | b'\t' | b'\r' | b'\n' => i += 1,
                b'\\' if next == Some(b'\n') => i += 2,
                b'#' => i = self.comment_end(i),
                b']' if next == Some(b']') && self.at(i + 2).is_none_or(super::ends_cond_word) => {
                    return Some(i + 2);
                }
                b'(' => {
                    depth += 1;
                    expect = Next::Operand;
                    i += 1;
                }
                b')' if depth > 0 => {
                    depth -= 1;
                    i += 1;
                }
                b'&' | b'|' if next == Some(b) => {
                    expect = Next::Operand;
                    i += 2;
                }
                b'<' | b'>' => {
                    expect = Next::RightSide;
                    i += 1;
                }
                b')' | b'&' | b'|' | b';' => return Some(i),
                _ => {
                    let end = self.word(i, false)?;
                    let text = unjoined(&self.s[i..end]);
                    i = end;
                    expect = match expect {
                        Next::Operand if *text == *b"!" => Next::Operand,
                        Next::Operand => Next::Operator,
                        Next::Operator if *text == *b"=~" => {
                            i = self.regex(i)?;
                            Next::Operand
                        }
                        Next::Operator | Next::RightSide => Next::RightSide,
                    };
                }
            }
        }
    }

    /// Past the regular expression after a `=~`, as
    /// [`Lexer::cond_regex`](super::Lexer::cond_regex) reads it.
    fn regex(&mut self, mut i: usize) -> Option<usize> {
        loop {
            match self.at(i) {
                Some(b' ' | b'\t' | b'\r') => i += 1,
                Some(b'\\') if self.at(i + 1) == Some(b'\n') => i += 2,
                _ => break,
            }
        }
        let mut depth = 0usize;
        while let Some(b) = self.at(i) {
            let next = self.at(i + 1);
            match b {
                b' ' | b'\t' | b'\r' | b'\n' | b')' if depth == 0 => break,
                b'&' if depth == 0 && next == Some(b'&') => break,
                b'(' => depth += 1,
                b')' => depth -= 1,
                b'\\' | b'\'' | b'"' | b'`' => {
                    i = self.quoted(i, false)?;
                    continue;
                }
                b'$' if next.is_some_and(|n| n != b')' && !n.is_ascii_whitespace()) => {
                    i = self.quoted(i, false)?;
                    continue;
                }
                _ => {}
            }
            i += 1;
        }
        Some(i.min(self.s.len()))
    }

    /// The newline or end of text that ends the comment at `i`.
    fn comment_end(&self, i: usize) -> usize {
        skip_past(self.s, i, b'\n').map_or(self.s.len(), |end| end - 1)
    }

    /// Whether the `[` whose inside starts at `from` opens the subscript of
    /// an assignment: its `]` comes before a `=` or `+=`.
    fn is_subscript(&mut self, from: usize) -> bool {
        self.subscript(from, &mut Vec::new())
            .is_some_and(|close| assigns(&self.s[close + 1..]))
    }

    /// The offset of the `]` closing a subscript whose inside starts at
    /// `start`: quotes, escapes and substitutions are skipped whole, and a
    /// newline outside them ends it. Notes in `closes` the answer from just
    /// past each `[` it crosses: the same scan, started there, ends at the
    /// same place.
    pub fn subscript(
        &mut self,
        start: usize,
        closes: &mut Vec<(usize, Option<usize>)>,
    ) -> Option<usize> {
        let mut open: Vec<usize> = Vec::new();
        let mut i = start;
        let found = loop {
            let Some(b) = self.at(i) else { break None };
            match b {
                b'\n' => break None,
                b'\\' | b'\'' | b'"' | b'$' | b'`' => {
                    match self.quoted(i, false) {
                        Some(next) => i = next,
                        None => break None,
                    }
                    continue;
                }
                b'[' => open.push(i + 1),
                b']' => match open.pop() {
                    Some(inner) => closes.push((inner, Some(i))),
                    None => break Some(i),
                },
                _ => {}
            }
            i += 1;
        };
        closes.extend(open.into_iter().map(|inner| (inner, None)));
        closes.push((start, found));
        found
    }

    /// The offset just past the escape, quoted string or expansion starting
    /// at `i` (a `\\`, quote, backquote or `$`), inside double quotes or
    /// not, or `None` if nothing ends it.
    pub fn quoted(&mut self, i: usize, in_dquotes: bool) -> Option<usize> {
        match self.s[i] {
            b'\\' => Some(i + 2),
            b'\'' if !in_dquotes => skip_past(self.s, i + 1, b'\''),
            b'"' => self.double_quoted(i + 1),
            b'`' => skip_escaping(self.s, i + 1, b'`'),
            b'$' => self.dollar(i + 1, in_dquotes),
            _ => Some(i + 1),
        }
    }

    /// Past what the `$` before `i` starts, as `Lexer::lex_dollar` reads it:
    /// after any line continuations, a `$(...)`, `${...}`, `$'...'` or `$$`.
    /// A `$` before anything else starts nothing.
    fn dollar(&mut self, mut i: usize, in_dquotes: bool) -> Option<usize> {
        while self.s.get(i..i + 2) == Some(b"\\\n") {
            i += 2;
        }
        match self.at(i) {
            Some(b'(') => Some(self.dollar_paren(i + 1)? + 1),
            Some(b'{') => Some(self.braces(i + 1, in_dquotes)? + 1),
            Some(b'\'') if !in_dquotes => skip_escaping(self.s, i + 1, b'\''),
            Some(b'$') => Some(i + 1),
            _ => Some(i),
        }
    }

    /// The offset just past the `"` closing a double-quoted string whose
    /// inside starts at `i`.
    fn double_quoted(&mut self, mut i: usize) -> Option<usize> {
        loop {
            match self.at(i)? {
                b'"' => return Some(i + 1),
                b'\\' | b'`' | b'$' => i = self.quoted(i, true)?,
                _ => i += 1,
            }
        }
    }

    /// The offset of the `}` closing a `${...}` whose inside starts at `i`.
    /// Inside double quotes, a `'` in it is an ordinary character, except in
    /// the pattern of a `#` or `%`, which double quotes around it do not quote.
    pub fn braces(&mut self, mut i: usize, in_dquotes: bool) -> Option<usize> {
        if crate::sys::stack_exhausted() {
            return None;
        }
        let in_dquotes = in_dquotes && !removes_pattern(&self.s[i..]);
        let mut depth = 0usize;
        loop {
            match self.at(i)? {
                b'}' if depth == 0 => return Some(i),
                b'}' => {
                    depth -= 1;
                    i += 1;
                }
                b'{' => {
                    depth += 1;
                    i += 1;
                }
                b'\\' | b'\'' | b'"' | b'`' | b'$' => i = self.quoted(i, in_dquotes)?,
                _ => i += 1,
            }
        }
    }
}

/// Where a `case` inside a command substitution is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CaseState {
    /// Between `case` and `in`.
    Subject,
    /// In a pattern list, with this many unquoted `(` open.
    Pattern(usize),
    /// In the commands of a case item.
    Body,
}

/// The word just read, where it changes what the next one may be.
#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum After {
    #[default]
    Other,
    /// `for` or `select`, and then the name.
    For,
    ForName,
    /// `function`, whose name comes before a command.
    Function,
    /// `time`, which may take a `-p`.
    Time,
    /// A `|`, a function's name, or the `-p` of a `time`: a command comes
    /// next, but there `time` is not reserved.
    NoTime,
    /// A `(` that nests, which a `)` right after makes a function's `()`.
    Paren,
    /// `coproc`, and then a name, taken for one before a compound command.
    Coproc,
    CoprocName,
}

/// The reserved words that `case` statements in a command substitution
/// are told apart by, so that the `)` ending a pattern is not taken for
/// the substitution's own.
#[derive(Default)]
struct CaseTracker {
    cases: Vec<CaseState>,
    /// At the start of a command, where words are reserved.
    command_start: bool,
    /// At the start of a pattern, where `(` is optional, `esac` can end
    /// the `case`, and no other word is reserved.
    pattern_start: bool,
    after: After,
}

impl CaseTracker {
    fn in_pattern(&self) -> bool {
        matches!(self.cases.last(), Some(CaseState::Pattern(_)))
    }

    const fn at_command(&self) -> bool {
        self.command_start && !self.pattern_start
    }

    /// A newline, `&` or `|`.
    fn separator(&mut self) {
        self.command_start = true;
        self.pattern_start = self.in_pattern();
        self.after = After::Other;
    }

    /// A `;`, or with `ends_item` a `;;`, `;&` or `;;&`.
    fn semicolon(&mut self, ends_item: bool) {
        if ends_item && self.cases.last() == Some(&CaseState::Body) {
            self.cases.pop();
            self.cases.push(CaseState::Pattern(0));
            self.pattern_start = true;
        }
        self.command_start = true;
        self.after = After::Other;
    }

    /// A `(`. False when it belongs to a pattern rather than nesting.
    fn open_paren(&mut self) -> bool {
        let start = std::mem::take(&mut self.pattern_start);
        self.after = After::Other;
        if let Some(CaseState::Pattern(open)) = self.cases.last_mut() {
            if !start {
                *open += 1;
            }
            self.command_start = false;
            return false;
        }
        self.command_start = true;
        self.after = After::Paren;
        true
    }

    /// A `)`. False when it belongs to a pattern rather than nesting.
    fn close_paren(&mut self) -> bool {
        self.command_start = true;
        self.after = if self.after == After::Paren {
            After::NoTime
        } else {
            After::Other
        };
        match self.cases.last_mut() {
            Some(CaseState::Pattern(open)) if *open > 0 => *open -= 1,
            Some(state @ CaseState::Pattern(_)) => *state = CaseState::Body,
            _ => return true,
        }
        false
    }

    /// A word.
    fn word(&mut self, word: &[u8]) {
        let at_command = self.at_command()
            || self.after == After::CoprocName
                && matches!(word, b"{" | b"if" | b"for" | b"while" | b"until" | b"case");
        let pattern_start = std::mem::take(&mut self.pattern_start);
        let after = std::mem::take(&mut self.after);
        self.command_start = false;
        match self.cases.last() {
            _ if at_command && word == b"case" => self.cases.push(CaseState::Subject),
            Some(CaseState::Subject) if word == b"in" => {
                self.cases.pop();
                self.cases.push(CaseState::Pattern(0));
                self.pattern_start = true;
            }
            Some(CaseState::Pattern(0)) if pattern_start && word == b"esac" => {
                self.cases.pop();
                self.command_start = true;
            }
            Some(CaseState::Body) if at_command && word == b"esac" => {
                self.cases.pop();
                self.command_start = true;
            }
            _ if at_command => match word {
                b"do" | b"done" | b"then" | b"else" | b"elif" | b"fi" | b"if" | b"while"
                | b"until" | b"{" | b"}" | b"!" => self.command_start = true,
                b"for" | b"select" => self.after = After::For,
                b"function" => self.after = After::Function,
                b"time" if !matches!(after, After::Time | After::NoTime | After::Coproc) => {
                    self.command_start = true;
                    self.after = After::Time;
                }
                b"coproc" => {
                    self.command_start = true;
                    self.after = After::Coproc;
                }
                b"-p" if after == After::Time => {
                    self.command_start = true;
                    self.after = After::NoTime;
                }
                _ if after == After::Coproc && is_name(word) => self.after = After::CoprocName,
                _ => {}
            },
            _ => match after {
                After::For if is_name(word) => self.after = After::ForName,
                After::ForName => self.command_start = word == b"do" || word == b"{",
                After::Function => {
                    self.command_start = true;
                    self.after = After::NoTime;
                }
                _ => {}
            },
        }
    }

    /// The end of a `(( ))` or `[[ ]]`, after which a word such as `then`
    /// is reserved.
    const fn compound(&mut self) {
        self.command_start = true;
        self.pattern_start = false;
        self.after = After::Other;
    }

    /// Anything else.
    const fn other(&mut self) {
        self.command_start = false;
        self.pattern_start = false;
        self.after = After::Other;
    }
}

/// Whether `s`, the text after a `${`, is a parameter's name and then a `#`
/// or `%`.
fn removes_pattern(s: &[u8]) -> bool {
    let s = match s {
        [b'!', b'a'..=b'z' | b'A'..=b'Z' | b'_', ..] => &s[1..],
        _ => s,
    };
    let name = s
        .iter()
        .take_while(|b| b.is_ascii_alphanumeric() || **b == b'_')
        .count();
    let after = match (name, s.first()) {
        (0, Some(b'@' | b'*' | b'#' | b'?' | b'-' | b'$' | b'!')) => 1,
        (0, _) => return false,
        _ => name,
    };
    matches!(s.get(after), Some(b'#' | b'%'))
}

/// `text`, part of a word, without its line continuations.
fn unjoined(text: &[u8]) -> Cow<'_, [u8]> {
    if !text.contains(&b'\n') {
        return Cow::Borrowed(text);
    }
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text;
    while let Some((&b, tail)) = rest.split_first() {
        rest = match (b, tail) {
            (b'\\', [b'\n', tail @ ..]) => tail,
            (b'\\', [escaped, tail @ ..]) => {
                out.extend([b'\\', *escaped]);
                tail
            }
            _ => {
                out.push(b);
                tail
            }
        };
    }
    Cow::Owned(out)
}

/// Whether `text` starts with the `=` or `+=` of an assignment.
pub fn assigns(text: &[u8]) -> bool {
    text.starts_with(b"=") || text.starts_with(b"+=")
}

fn is_name(text: &[u8]) -> bool {
    std::str::from_utf8(text).is_ok_and(crate::expand::is_name)
}

fn is_array_head(text: &[u8]) -> bool {
    std::str::from_utf8(text).is_ok_and(super::is_array_head)
}

/// The delimiter of the here-document whose operator `<<` ends just before
/// `s[i]`, with its quotes removed; whether it is `<<-`; and the offset
/// just past it.
fn heredoc_delimiter(s: &[u8], mut i: usize) -> (Vec<u8>, bool, usize) {
    let strip_tabs = s.get(i) == Some(&b'-');
    if strip_tabs {
        i += 1;
    }
    while matches!(s.get(i), Some(b' ' | b'\t')) {
        i += 1;
    }
    let mut delim = Vec::new();
    let mut quote = None;
    while let Some(&b) = s.get(i) {
        match (quote, b) {
            (None, b' ' | b'\t' | b'\n' | b';' | b'&' | b'|' | b'(' | b')' | b'<' | b'>') => break,
            (None, b'\'' | b'"') => quote = Some(b),
            (Some(q), _) if q == b => quote = None,
            // As in `Lexer::lex_heredoc`: a line continuation is dropped.
            (None, b'\\') if s.get(i + 1) == Some(&b'\n') => i += 1,
            (None, b'\\') => {
                i += 1;
                delim.extend(s.get(i));
            }
            (Some(b'"'), b'\\') if matches!(s.get(i + 1), Some(b'"' | b'\\' | b'$' | b'`')) => {
                i += 1;
                delim.extend(s.get(i));
            }
            _ => delim.push(b),
        }
        i += 1;
    }
    (delim, strip_tabs, i.min(s.len()))
}

/// The offset just past the line that ends a here-document body starting
/// at `s[i]`, or `None` if no line does.
fn heredoc_body_end(s: &[u8], mut i: usize, delim: &[u8], strip_tabs: bool) -> Option<usize> {
    while i < s.len() {
        let end = s[i..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(s.len(), |n| i + n);
        let mut line = &s[i..end];
        if strip_tabs {
            while let [b'\t', rest @ ..] = line {
                line = rest;
            }
        }
        if line == delim {
            return Some((end + 1).min(s.len()));
        }
        i = end + 1;
    }
    None
}

/// The offset of the `)` that closes parentheses open since before `i`,
/// counting parentheses only.
pub fn arith_close(s: &[u8], mut i: usize) -> Option<usize> {
    let mut depth = 0usize;
    loop {
        match *s.get(i)? {
            b'(' => depth += 1,
            b')' if depth == 0 => return Some(i),
            b')' => depth -= 1,
            _ => {}
        }
        i += 1;
    }
}

/// The offset just past the `))` closing an arithmetic expression whose
/// inside starts at `i`. `None` when the parentheses do not end in `))`, as
/// in `$((a) )`, which is a command substitution instead.
pub fn arith_end(s: &[u8], i: usize) -> Option<usize> {
    let close = arith_close(s, i)?;
    (s.get(close + 1) == Some(&b')')).then_some(close + 2)
}

/// The offset just past the next `close` in `s` from `i`.
fn skip_past(s: &[u8], i: usize, close: u8) -> Option<usize> {
    s.get(i..)?
        .iter()
        .position(|&c| c == close)
        .map(|n| i + n + 1)
}

/// The offset just past the next `close` in `s` from `i` that no backslash
/// escapes: the end of a backtick substitution or a `$'...'`.
fn skip_escaping(s: &[u8], mut i: usize, close: u8) -> Option<usize> {
    loop {
        match *s.get(i)? {
            b if b == close => return Some(i + 1),
            b'\\' => i += 2,
            _ => i += 1,
        }
    }
}
