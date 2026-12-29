//! Extended patterns (bash's `extglob`): `?(a|b)`, `*(a|b)`, `+(a|b)`,
//! `@(a|b)` and `!(a|b)`, alongside `*`, `?` and bracket expressions.
//!
//! Matching works out, for each part of a pattern, every text position it
//! can end at from a given start, rather than backtracking: `!(...)` needs
//! the full set anyway. Each group's set is computed once per start, which
//! keeps nested groups polynomial in the lengths.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

thread_local! {
    static ENABLED: Cell<bool> = const { Cell::new(true) };
}

/// Whether extended patterns are recognized (`shopt extglob`, on by
/// default).
#[must_use]
pub fn enabled() -> bool {
    ENABLED.get()
}

/// `shopt -s extglob` or `shopt -u extglob`.
pub fn set_enabled(on: bool) {
    ENABLED.set(on);
}

/// One part of a pattern.
enum Node {
    Char(char),
    /// `?`: any one character.
    Any,
    /// `*`: any run of characters.
    Star,
    /// A bracket expression, as the range of pattern characters it spans.
    Bracket(usize, usize),
    /// `op(alt|alt...)`, `op` being one of `? * + @ !`; `id` numbers the
    /// pattern's groups from 0.
    Group {
        op: char,
        id: usize,
        alts: Vec<Vec<Self>>,
    },
}

/// Whether `pattern` uses extended pattern syntax: one of `? * + @ !`
/// directly before an unescaped `(`.
#[must_use]
pub fn has_extglob(pattern: &str) -> bool {
    let mut prev = '\0';
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            chars.next();
            prev = '\0';
            continue;
        }
        if c == '(' && matches!(prev, '?' | '*' | '+' | '@' | '!') {
            return true;
        }
        prev = c;
    }
    false
}

/// Matches `text` against `pattern` as `[[ == ]]` does: extended patterns
/// are recognized even where `shopt -u extglob` turned them off.
#[must_use]
pub fn cond_match(pattern: &str, text: &str, nocase: bool) -> bool {
    has_extglob(pattern)
        .then(|| ext_match(pattern, text, nocase))
        .flatten()
        .unwrap_or_else(|| crate::expand::glob_match_case(pattern, text, nocase))
}

/// Matches `text` against extended pattern `pattern`, ignoring case with
/// `nocase`. `None` if the pattern is not well formed (an unclosed group),
/// for the caller to fall back to matching it as an ordinary pattern.
#[must_use]
pub fn ext_match(pattern: &str, text: &str, nocase: bool) -> Option<bool> {
    let pattern = Compiled::new(pattern)?;
    let t: Vec<char> = text.chars().collect();
    Some(
        pattern
            .matcher(&t, nocase)
            .ends(&pattern.nodes, 0)
            .get(t.len()),
    )
}

/// The leftmost-longest non-empty match of `pattern` in `text` from byte
/// `from`. `Err` if the pattern is not well formed. One matcher serves every start, so a
/// group's matches from a position are worked out once.
pub fn ext_search(pattern: &str, text: &str, from: usize) -> Result<Option<(usize, usize)>, ()> {
    let pattern = Compiled::new(pattern).ok_or(())?;
    let offsets: Vec<usize> = text
        .char_indices()
        .map(|(i, _)| i)
        .chain([text.len()])
        .collect();
    let t: Vec<char> = text.chars().collect();
    let (m, nodes) = (pattern.matcher(&t, false), &pattern.nodes);
    let first = offsets.partition_point(|&o| o < from);
    for start in first..t.len() {
        if let Some(end) = m.ends(nodes, start).iter().next_back()
            && end > start
        {
            return Ok(Some((offsets[start], offsets[end])));
        }
    }
    Ok(None)
}

/// Where the longest match of `pattern` (or with `!longest`, the shortest)
/// anchored at the start of `text` ends, or with `from_end`, where the one
/// anchored at its end starts. `Err` if the pattern is not well formed.
/// One matcher serves every candidate, so a group's matches from a
/// position are worked out once, not once per candidate.
pub fn ext_anchored(
    pattern: &str,
    text: &str,
    from_end: bool,
    longest: bool,
) -> Result<Option<usize>, ()> {
    let pattern = Compiled::new(pattern).ok_or(())?;
    let offsets: Vec<usize> = text
        .char_indices()
        .map(|(i, _)| i)
        .chain([text.len()])
        .collect();
    let t: Vec<char> = text.chars().collect();
    let (m, nodes) = (pattern.matcher(&t, false), &pattern.nodes);
    let n = t.len();
    let found = if from_end {
        let fits = |&start: &usize| m.ends(nodes, start).get(n);
        if longest {
            (0..=n).find(fits)
        } else {
            (0..=n).rev().find(fits)
        }
    } else {
        let ends = m.ends(nodes, 0);
        if longest {
            ends.iter().next_back()
        } else {
            ends.iter().next()
        }
    };
    Ok(found.map(|i| offsets[i]))
}

/// A parsed pattern.
struct Compiled {
    p: Vec<char>,
    nodes: Vec<Node>,
    groups: usize,
}

impl Compiled {
    /// `None` if `pattern` is not well formed.
    fn new(pattern: &str) -> Option<Self> {
        let p: Vec<char> = pattern.chars().collect();
        let mut groups = 0;
        let (nodes, end) = parse(&p, 0, false, &mut groups)?;
        (end == p.len()).then_some(Self { p, nodes, groups })
    }

    fn matcher<'a>(&'a self, t: &'a [char], nocase: bool) -> Matcher<'a> {
        let memo = || RefCell::new(vec![Vec::new(); self.groups]);
        Matcher {
            p: &self.p,
            t,
            nocase,
            groups: memo(),
            passes: memo(),
        }
    }
}

/// Parses `p` from `i` until its end, or with `in_group`, until the `|` or
/// `)` that ends one alternative. Returns the nodes and where it stopped;
/// `groups` counts the groups.
fn parse(
    p: &[char],
    mut i: usize,
    in_group: bool,
    groups: &mut usize,
) -> Option<(Vec<Node>, usize)> {
    let mut nodes = Vec::new();
    while i < p.len() {
        let c = p[i];
        if in_group && (c == '|' || c == ')') {
            return Some((nodes, i));
        }
        if matches!(c, '?' | '*' | '+' | '@' | '!') && p.get(i + 1) == Some(&'(') {
            let mut alts = Vec::new();
            let mut j = i + 2;
            loop {
                let (alt, end) = parse(p, j, true, groups)?;
                alts.push(alt);
                match p.get(end) {
                    Some('|') => j = end + 1,
                    Some(')') => {
                        j = end + 1;
                        break;
                    }
                    _ => return None,
                }
            }
            nodes.push(Node::Group {
                op: c,
                id: *groups,
                alts,
            });
            *groups += 1;
            i = j;
            continue;
        }
        match c {
            '\\' if i + 1 < p.len() => {
                nodes.push(Node::Char(p[i + 1]));
                i += 2;
            }
            '*' => {
                nodes.push(Node::Star);
                i += 1;
            }
            '?' => {
                nodes.push(Node::Any);
                i += 1;
            }
            '[' => {
                if let Some(end) = bracket_end(p, i) {
                    nodes.push(Node::Bracket(i, end));
                    i = end;
                } else {
                    nodes.push(Node::Char('['));
                    i += 1;
                }
            }
            _ => {
                nodes.push(Node::Char(c));
                i += 1;
            }
        }
    }
    (!in_group).then_some((nodes, i))
}

/// The index just past the `]` closing the bracket expression at `p[i]`.
fn bracket_end(p: &[char], i: usize) -> Option<usize> {
    let mut j = i + 1;
    if matches!(p.get(j), Some('!' | '^')) {
        j += 1;
    }
    if p.get(j) == Some(&']') {
        j += 1;
    }
    while j < p.len() {
        match p[j] {
            ']' => return Some(j + 1),
            '[' if p.get(j + 1) == Some(&':') => {
                let close = p[j + 2..].windows(2).position(|w| w == [':', ']'])?;
                j += close + 4;
            }
            '\\' => j += 2,
            _ => j += 1,
        }
    }
    None
}

/// A set of text positions, `0..=len`.
#[derive(Clone)]
struct Positions(Box<[u64]>);

impl Positions {
    fn new(len: usize) -> Self {
        Self(vec![0; len / 64 + 1].into())
    }

    fn get(&self, i: usize) -> bool {
        self.0[i / 64] & (1 << (i % 64)) != 0
    }

    fn set(&mut self, i: usize) {
        self.0[i / 64] |= 1 << (i % 64);
    }

    fn union(&mut self, other: &Self) {
        for (word, more) in self.0.iter_mut().zip(&other.0) {
            *word |= more;
        }
    }

    /// Adds every position from `from` to `len`, minus those in `except`.
    fn fill_from(&mut self, from: usize, len: usize, except: Option<&Self>) {
        for (w, word) in self.0.iter_mut().enumerate() {
            let lo = w * 64;
            if lo + 63 < from || lo > len {
                continue;
            }
            let mut bits = u64::MAX;
            if from > lo {
                bits &= u64::MAX << (from - lo);
            }
            if len - lo < 63 {
                bits &= u64::MAX >> (63 - (len - lo));
            }
            if let Some(except) = except {
                bits &= !except.0[w];
            }
            *word |= bits;
        }
    }

    fn iter(&self) -> impl DoubleEndedIterator<Item = usize> + '_ {
        self.0
            .iter()
            .enumerate()
            .flat_map(|(w, &word)| Bits(word).map(move |b| w * 64 + b))
    }

    fn is_empty(&self) -> bool {
        self.0.iter().all(|&w| w == 0)
    }
}

/// The set bits of a word, lowest first.
struct Bits(u64);

impl Iterator for Bits {
    type Item = usize;

    fn next(&mut self) -> Option<usize> {
        let bit = self.0.trailing_zeros();
        (bit < 64).then(|| {
            self.0 &= self.0 - 1;
            bit as usize
        })
    }
}

impl DoubleEndedIterator for Bits {
    fn next_back(&mut self) -> Option<usize> {
        let bit = 63_u32.checked_sub(self.0.leading_zeros())?;
        self.0 &= !(1 << bit);
        Some(bit as usize)
    }
}

/// Memoized positions per group and start position, each group's filled in
/// as it is first used.
type Memo = RefCell<Vec<Vec<Option<Rc<Positions>>>>>;

struct Matcher<'a> {
    p: &'a [char],
    t: &'a [char],
    nocase: bool,
    /// Where a group can end from a start.
    groups: Memo,
    /// Where one pass through a group's alternatives can end from a start:
    /// `*(...)` and `+(...)` repeat it from many starts.
    passes: Memo,
}

impl Matcher<'_> {
    fn same(&self, a: char, b: char) -> bool {
        a == b || (self.nocase && a.to_lowercase().eq(b.to_lowercase()))
    }

    /// Every position `seq` can end at, starting from `start`.
    fn ends(&self, seq: &[Node], start: usize) -> Positions {
        let len = self.t.len();
        let mut at = Positions::new(len);
        at.set(start);
        for node in seq {
            let mut next = Positions::new(len);
            match node {
                Node::Star => {
                    if let Some(first) = at.iter().next() {
                        next.fill_from(first, len, None);
                    }
                }
                Node::Group { op, id, alts } => {
                    for pos in at.iter() {
                        next.union(&self.group(*op, *id, alts, pos));
                    }
                }
                _ => {
                    for pos in at.iter().filter(|&pos| pos < len) {
                        if self.one(node, self.t[pos]) {
                            next.set(pos + 1);
                        }
                    }
                }
            }
            at = next;
            if at.is_empty() {
                break;
            }
        }
        at
    }

    /// Whether `node`, one that matches a single character, matches `c`.
    fn one(&self, node: &Node, c: char) -> bool {
        match *node {
            Node::Char(want) => self.same(want, c),
            Node::Any => true,
            Node::Bracket(from, to) => self.bracket(from, to, c),
            Node::Star | Node::Group { .. } => false,
        }
    }

    fn bracket(&self, from: usize, to: usize, c: char) -> bool {
        let matches = |c: char| crate::expand::bracket_matches(&self.p[from..to], c);
        matches(c)
            || (self.nocase && (c.to_lowercase().any(&matches) || c.to_uppercase().any(&matches)))
    }

    /// `memo`'s entry for group `id` at `pos`, worked out by `make` once.
    fn memoized(
        &self,
        memo: &Memo,
        id: usize,
        pos: usize,
        make: impl FnOnce() -> Positions,
    ) -> Rc<Positions> {
        if let Some(Some(known)) = memo.borrow()[id].get(pos) {
            return Rc::clone(known);
        }
        let found = Rc::new(make());
        let mut memo = memo.borrow_mut();
        if memo[id].is_empty() {
            memo[id] = vec![None; self.t.len() + 1];
        }
        memo[id][pos] = Some(Rc::clone(&found));
        found
    }

    /// Where one pass through `alts` can end from `from`.
    fn pass(&self, id: usize, alts: &[Vec<Node>], from: usize) -> Rc<Positions> {
        self.memoized(&self.passes, id, from, || {
            let mut ends = Positions::new(self.t.len());
            for alt in alts {
                ends.union(&self.ends(alt, from));
            }
            ends
        })
    }

    fn group(&self, op: char, id: usize, alts: &[Vec<Node>], pos: usize) -> Rc<Positions> {
        self.memoized(&self.groups, id, pos, || {
            let len = self.t.len();
            let mut out = Positions::new(len);
            match op {
                '@' => out.union(&self.pass(id, alts, pos)),
                '?' => {
                    out.set(pos);
                    out.union(&self.pass(id, alts, pos));
                }
                '*' | '+' => {
                    // Repeat from every position reached until nothing new is.
                    if op == '*' {
                        out.set(pos);
                    }
                    let mut seen = Positions::new(len);
                    let mut frontier = vec![pos];
                    while let Some(from) = frontier.pop() {
                        if seen.get(from) {
                            continue;
                        }
                        seen.set(from);
                        let ends = self.pass(id, alts, from);
                        out.union(&ends);
                        frontier.extend(ends.iter().filter(|&i| !seen.get(i)));
                    }
                }
                // `!(...)`: any run that no alternative matches whole.
                _ => out.fill_from(pos, len, Some(&self.pass(id, alts, pos))),
            }
            out
        })
    }
}
