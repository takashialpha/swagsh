use std::borrow::Cow;
use std::fmt;

use rustc_hash::{FxBuildHasher, FxHashMap};

// Bytes from 0x80 up are part of a multi-byte UTF-8 character.
const UTF8_CONT_START: u8 = 0x80;
const UTF8_CONT_END: u8 = 0xBF;

// Where a lexed word's single-quoted text starts and ends, for the
// parser. In the source these characters are escaped (`is_marker`).
pub const QUOTE_START: char = '\x01';
pub const QUOTE_END: char = '\x02';
/// Marks a process substitution in a lexed word: followed by `<` or `>`,
/// then the command as a `$(...)`.
pub const PROC_SUB: char = '\x03';
pub const QUOTE_START_BYTE: u8 = QUOTE_START as u8;
pub const QUOTE_END_BYTE: u8 = QUOTE_END as u8;

/// Whether source byte `b` is one of the characters a lexed word uses as a
/// marker, and so has to be escaped to stand for itself.
pub const fn is_marker(b: u8) -> bool {
    matches!(b, 0x01..=0x03)
}

/// Every syntactic atom the shell lexer can emit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Token {
    Word(String),
    Pipe,
    /// `|&`: a pipe that takes standard error too.
    PipeAnd,
    OrOr,
    Ampersand,
    AndAnd,
    Semi,
    SemiSemi,
    /// `;&`, ending a `case` arm that falls through.
    SemiAmp,
    /// `;;&`, ending a `case` arm after which matching goes on.
    SemiSemiAmp,
    LParen,
    RParen,
    LBrace,
    RBrace,
    Bang,
    Redir(RedirToken),
    HereDoc {
        body: String,
        quoted: bool,
        /// `N<<`: the descriptor the body goes to, standard input if `None`.
        fd: Option<i32>,
        /// `{name}<<`: the shell picks the descriptor and sets `name`.
        fd_var: Option<Box<str>>,
    },
    HereString {
        word: String,
        fd: Option<i32>,
        fd_var: Option<Box<str>>,
    },
    /// `(( expression ))`, with the expression's text.
    ArithCmd(String),
    /// `name=(items)` or `name+=(items)`.
    ArrayAssign(Box<ArrayLiteral>),
    If,
    Then,
    Else,
    Elif,
    Fi,
    For,
    In,
    Do,
    Done,
    While,
    Until,
    Case,
    Esac,
    Function,
    Newline,
    Eof,
}

/// A token inside `[[ ... ]]`, where `(`, `)`, `<` and `>` belong to the
/// expression rather than to the shell, and newlines are blanks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CondToken {
    Word(String),
    And,
    Or,
    Not,
    LParen,
    RParen,
    Less,
    Greater,
    /// The closing `]]`.
    End,
}

/// The text of `name=(items)`: `head` is `name=` or `name+=`, and each item
/// is lexed as a word. Boxed in its token, which it would otherwise make
/// twice as large.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArrayLiteral {
    pub head: String,
    pub items: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedirToken {
    pub kind: RedirKind,
    pub fd: Option<i32>,
    /// `{name}>file`: the variable that gets the descriptor's number.
    /// Boxed, as rare: it would otherwise make every token larger.
    pub fd_var: Option<Box<str>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedirKind {
    Out,
    /// `>|`: like `>`, but overrides `set -C`.
    Clobber,
    Append,
    In,
    /// `<>`: open for reading and writing.
    ReadWrite,
    OutFd,
    InFd,
    BothOut,
    BothAppend,
}

impl fmt::Display for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Word(w) => write!(f, "Word({w:?})"),
            Self::Pipe => f.write_str("|"),
            Self::PipeAnd => f.write_str("|&"),
            Self::OrOr => f.write_str("||"),
            Self::Ampersand => f.write_str("&"),
            Self::AndAnd => f.write_str("&&"),
            Self::Semi => f.write_str(";"),
            Self::SemiSemi => f.write_str(";;"),
            Self::SemiAmp => f.write_str(";&"),
            Self::SemiSemiAmp => f.write_str(";;&"),
            Self::LParen => f.write_str("("),
            Self::RParen => f.write_str(")"),
            Self::LBrace => f.write_str("{"),
            Self::RBrace => f.write_str("}"),
            Self::Bang => f.write_str("!"),
            Self::Newline => f.write_str("\\n"),
            Self::Eof => f.write_str("<EOF>"),
            Self::HereDoc { .. } => f.write_str("here-doc"),
            Self::ArrayAssign(literal) => write!(f, "{}(", literal.head),
            _ => write!(f, "{self:?}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LexError {
    pub line: usize,
    pub col: usize,
    pub msg: &'static str,
    /// Input ran out inside a quote or substitution, so the REPL reads another
    /// line rather than reporting an error.
    pub incomplete: bool,
}

impl fmt::Display for LexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "lex error at {}:{}: {}", self.line, self.col, self.msg)
    }
}

impl std::error::Error for LexError {}

pub struct Lexer<'src> {
    text: &'src str,
    src: &'src [u8],
    pos: usize,
    line: usize,
    col: usize,
    /// Delimiter and `<<-` flag of each here-doc lexed on the current line,
    /// in source order. POSIX starts their bodies after the next newline
    /// token, so they are read only once the lexer reaches it.
    pending_heredocs: Vec<(String, bool)>,
    /// A newline has been lexed, so `pending_heredocs` read their bodies
    /// before the next token. Deferred to then, rather than done at the
    /// newline, so a here-doc queued in between (from an alias expanded
    /// after the parser looked ahead past the newline) still gets its body.
    bodies_due: bool,
    heredoc_bodies: Vec<String>,
    /// Where here-doc bodies were read: by the offset just past the newline
    /// before them, the offset and line just past each. After a
    /// [`Lexer::rewind`] the newline is lexed again with only the here-docs
    /// after the rewind point pending, the last of those bodies: the ones
    /// before must be skipped rather than read as commands.
    read_bodies: FxHashMap<usize, Vec<(usize, usize)>>,
    /// A here-doc body running into the end of input is reported through
    /// [`Lexer::heredoc_ran_out`] instead of with a warning.
    hold_unterminated: bool,
    heredoc_ran_out: bool,
    /// What [`subscript_close`] gives from each offset just past a `[`
    /// that an earlier scan crossed, sorted by offset: without it, a line
    /// of `name[` words is scanned to its end once per word.
    subscript_closes: Vec<(usize, Option<usize>)>,
}

impl<'src> Lexer<'src> {
    #[must_use]
    pub const fn new(src: &'src str) -> Self {
        Self {
            text: src,
            src: src.as_bytes(),
            pos: 0,
            line: 1,
            col: 1,
            pending_heredocs: Vec::new(),
            bodies_due: false,
            heredoc_bodies: Vec::new(),
            read_bodies: FxHashMap::with_hasher(FxBuildHasher),
            hold_unterminated: false,
            heredoc_ran_out: false,
            subscript_closes: Vec::new(),
        }
    }

    /// Bodies read since the last call, one per [`Token::HereDoc`] emitted
    /// before the newline that ended them, in the same order. Those tokens
    /// carry an empty `body` until the caller fills it in from here.
    pub fn take_heredoc_bodies(&mut self) -> Vec<String> {
        std::mem::take(&mut self.heredoc_bodies)
    }

    /// Whether only blanks and comments are left.
    pub fn is_exhausted(&mut self) -> bool {
        self.read_due_heredocs();
        loop {
            self.skip_whitespace();
            if self.peek() == Some(b'#') {
                self.skip_comment();
            } else {
                return self.peek().is_none();
            }
        }
    }

    /// Takes the here-docs lexed but not yet given a body, for a lexer that
    /// will not reach another newline (an alias's value).
    pub fn take_pending_heredocs(&mut self) -> Vec<(String, bool)> {
        std::mem::take(&mut self.pending_heredocs)
    }

    /// Queues a here-doc lexed elsewhere (in an alias's value) to take its
    /// body from this lexer's input, as the `at`-th of those still pending.
    pub fn insert_pending_heredoc(&mut self, at: usize, delim: String, strip_tabs: bool) {
        let at = at.min(self.pending_heredocs.len());
        self.pending_heredocs.insert(at, (delim, strip_tabs));
    }

    fn read_due_heredocs(&mut self) {
        if !std::mem::take(&mut self.bodies_due) {
            return;
        }
        let again = self.pending_heredocs.len();
        if let Some(ends) = self.read_bodies.get(&self.pos) {
            let skipped = ends.len().saturating_sub(again);
            if let Some(&(end, line)) = skipped.checked_sub(1).and_then(|i| ends.get(i)) {
                self.pos = end;
                self.line = line;
                self.col = 1;
            }
            self.read_pending_heredocs();
            return;
        }
        let start = self.pos;
        let ends = self.read_pending_heredocs();
        if !ends.is_empty() {
            self.read_bodies.insert(start, ends);
        }
    }

    /// Reads the pending here-docs' bodies: where each ends, and the line
    /// after it.
    fn read_pending_heredocs(&mut self) -> Vec<(usize, usize)> {
        let pending = std::mem::take(&mut self.pending_heredocs);
        let mut ends = Vec::with_capacity(pending.len());
        for (delim, strip_tabs) in pending {
            let body = self.read_heredoc_body(&delim, strip_tabs);
            self.heredoc_bodies.push(body);
            ends.push((self.pos, self.line));
        }
        ends
    }

    /// Byte offset of the next unread character.
    #[inline]
    #[must_use]
    pub const fn offset(&self) -> usize {
        self.pos
    }

    /// Current source position: called by the parser before each token advance
    /// to attach accurate span information.
    #[inline]
    #[must_use]
    pub const fn position(&self) -> (usize, usize) {
        (self.line, self.col)
    }

    #[inline]
    fn peek(&self) -> Option<u8> {
        self.src.get(self.pos).copied()
    }

    #[inline]
    fn peek2(&self) -> Option<u8> {
        self.src.get(self.pos + 1).copied()
    }

    #[inline]
    fn advance(&mut self) -> Option<u8> {
        let b = self.src.get(self.pos).copied()?;
        self.pos += 1;
        if b == b'\n' {
            self.line += 1;
            self.col = 1;
        } else {
            self.col += 1;
        }
        Some(b)
    }

    #[inline]
    const fn err(&self, msg: &'static str) -> LexError {
        LexError {
            line: self.line,
            col: self.col,
            msg,
            incomplete: false,
        }
    }

    /// Like `err`, but for the "source ended before this quote or
    /// substitution closed" case; see `LexError::incomplete`.
    #[inline]
    const fn err_incomplete(&self, msg: &'static str) -> LexError {
        LexError {
            line: self.line,
            col: self.col,
            msg,
            incomplete: true,
        }
    }

    /// Pushes the UTF-8 character whose first byte, at `start`, `advance` just
    /// returned.
    #[inline]
    fn push_utf8(&mut self, buf: &mut String, start: usize) {
        while matches!(self.peek(), Some(UTF8_CONT_START..=UTF8_CONT_END)) {
            self.advance();
        }
        // From a lead byte through its continuation bytes: one character.
        buf.push_str(&self.text[start..self.pos]);
    }

    fn skip_whitespace(&mut self) {
        while let Some(b) = self.peek() {
            match b {
                b' ' | b'\t' | b'\r' => {
                    self.advance();
                }
                b'\\' if self.peek2() == Some(b'\n') => {
                    self.advance();
                    self.advance();
                }
                _ => break,
            }
        }
    }

    /// Skips the line continuations at the current position: after a `$`,
    /// what follows them decides what the `$` starts, as in bash.
    fn skip_line_continuations(&mut self) -> &mut Self {
        while self.peek() == Some(b'\\') && self.peek2() == Some(b'\n') {
            self.advance();
            self.advance();
        }
        self
    }

    fn skip_comment(&mut self) {
        while let Some(b) = self.peek() {
            if b == b'\n' {
                break;
            }
            self.advance();
        }
    }

    /// The rest of a `'...'` string, after its opening quote, as it stands.
    fn lex_single_quoted(&mut self, buf: &mut String) -> Result<(), LexError> {
        loop {
            match self.advance() {
                None => return Err(self.err_incomplete("unterminated single-quoted string")),
                Some(b'\'') => break,
                Some(b) if b < UTF8_CONT_START => buf.push(b as char),
                Some(_) => self.push_utf8(buf, self.pos - 1),
            }
        }
        Ok(())
    }

    /// The rest of a `'...'` string in a word, between quote markers.
    fn lex_single_quoted_word(&mut self, buf: &mut String) -> Result<(), LexError> {
        let start = buf.len();
        buf.push(QUOTE_START);
        self.lex_single_quoted(buf)?;
        buf.push(QUOTE_END);
        escape_markers(buf, start + 1, buf.len() - 1);
        Ok(())
    }

    /// The rest of a `"..."` string, after its opening quote. In a word
    /// (`marked`), a source character that is also a marker is written
    /// backslash-escaped.
    fn lex_double_quoted(&mut self, buf: &mut String, marked: bool) -> Result<(), LexError> {
        buf.push('"');
        loop {
            match self.advance() {
                None => return Err(self.err_incomplete("unterminated double-quoted string")),
                Some(b'"') => {
                    buf.push('"');
                    break;
                }
                Some(b'\\') => match self.peek() {
                    Some(b @ (b'$' | b'`' | b'"' | b'\\' | b'\n')) => {
                        self.advance();
                        if b != b'\n' {
                            buf.push('\\');
                            buf.push(b as char);
                        }
                    }
                    // A backslash before a marker is a literal one, so it is
                    // written escaped, ahead of the escaped marker.
                    Some(b) if marked && is_marker(b) => buf.push_str("\\\\"),
                    _ => {
                        buf.push('\\');
                    }
                },
                // A backtick body ends only at its closing backtick, so its
                // quotes do not end the string (`"`echo "a b"`"`).
                Some(b'`') => self.lex_backtick(buf)?,
                // `$(...)` and `${...}` can hold quotes of their own (`"$(echo "x")"`),
                // so they are lexed as at top level, not as string text.
                Some(b'$') => match self.skip_line_continuations().peek() {
                    Some(b'(') => {
                        self.advance();
                        self.lex_cmd_sub(buf, marked)?;
                    }
                    Some(b'{') => {
                        self.advance();
                        self.lex_param_expand(buf, true, marked)?;
                    }
                    // `$$` is a parameter: the `$` after it starts nothing,
                    // so `"$$(x)"` is the PID and then `(x)`, as in bash.
                    Some(b'$') => {
                        self.advance();
                        buf.push_str("$$");
                    }
                    _ => buf.push('$'),
                },
                Some(b) if marked && is_marker(b) => {
                    buf.push('\\');
                    buf.push(b as char);
                }
                Some(b) if b < UTF8_CONT_START => buf.push(b as char),
                Some(_) => self.push_utf8(buf, self.pos - 1),
            }
        }
        Ok(())
    }

    /// The rest of a `$(...)`, after its `(`. In a word (`marked`), marker
    /// bytes in it are escaped (see [`push_source`]).
    fn lex_cmd_sub(&mut self, buf: &mut String, marked: bool) -> Result<(), LexError> {
        let Some(len) = dollar_paren_len(&self.src[self.pos..]) else {
            while self.advance().is_some() {}
            return Err(self.err_incomplete("unterminated command substitution"));
        };
        let start = self.pos;
        for _ in 0..=len {
            self.advance();
        }
        buf.push_str("$(");
        // Just past an ASCII `(` to just past an ASCII `)`.
        let text = &self.text[start..self.pos];
        push_source(buf, text, marked);
        Ok(())
    }

    /// The rest of a `${...}`, after its `{`, `in_dquotes` or not. In a word
    /// (`marked`), marker bytes in it are escaped (see [`push_source`]).
    fn lex_param_expand(
        &mut self,
        buf: &mut String,
        in_dquotes: bool,
        marked: bool,
    ) -> Result<(), LexError> {
        let Some(len) = param_len(&self.src[self.pos..], in_dquotes) else {
            while self.advance().is_some() {}
            return Err(self.err_incomplete("unterminated parameter expansion"));
        };
        let start = self.pos;
        for _ in 0..=len {
            self.advance();
        }
        buf.push_str("${");
        // Just past an ASCII `{` to just past an ASCII `}`.
        let text = &self.text[start..self.pos];
        push_source(buf, text, marked);
        Ok(())
    }

    fn lex_backtick(&mut self, buf: &mut String) -> Result<(), LexError> {
        buf.push('`');
        loop {
            match self.advance() {
                None => return Err(self.err_incomplete("unterminated backtick substitution")),
                Some(b'`') => {
                    buf.push('`');
                    break;
                }
                Some(b'\\') => {
                    buf.push('\\');
                    if let Some(n) = self.advance() {
                        if n < UTF8_CONT_START {
                            buf.push(n as char);
                        } else {
                            self.push_utf8(buf, self.pos - 1);
                        }
                    }
                }
                Some(b) if b < UTF8_CONT_START => buf.push(b as char),
                Some(_) => self.push_utf8(buf, self.pos - 1),
            }
        }
        Ok(())
    }

    fn lex_heredoc(&mut self, strip_tabs: bool, fd: Option<i32>) -> Result<Token, LexError> {
        self.skip_whitespace();
        let mut delim = String::new();
        let mut quoted = false;
        loop {
            match self.peek() {
                None
                | Some(b'\n' | b' ' | b'\t' | b';' | b'|' | b'&' | b'<' | b'>' | b'(' | b')') => {
                    break;
                }
                Some(b'\'') => {
                    self.advance();
                    self.lex_single_quoted(&mut delim)?;
                    quoted = true;
                }
                // A quoted delimiter leaves the body unexpanded; inside the
                // quotes a backslash only escapes `"`, `\\`, `$` and `` ` ``.
                Some(b'"') => {
                    self.advance();
                    loop {
                        match self.peek() {
                            None => return Err(self.err("unterminated double quote")),
                            Some(b'"') => {
                                self.advance();
                                break;
                            }
                            Some(b'\\')
                                if matches!(self.peek2(), Some(b'"' | b'\\' | b'$' | b'`')) =>
                            {
                                self.advance();
                                let start = self.pos;
                                self.advance();
                                self.push_utf8(&mut delim, start);
                            }
                            Some(_) => {
                                let start = self.pos;
                                self.advance();
                                self.push_utf8(&mut delim, start);
                            }
                        }
                    }
                    quoted = true;
                }
                // A line continuation, gone before the word is read.
                Some(b'\\') if self.peek2() == Some(b'\n') => {
                    self.advance();
                    self.advance();
                }
                Some(b'\\') => {
                    self.advance();
                    match self.advance() {
                        None => break,
                        Some(b) if b < UTF8_CONT_START => delim.push(b as char),
                        Some(_) => self.push_utf8(&mut delim, self.pos - 1),
                    }
                    quoted = true;
                }
                // Decoded whole, so a non-ASCII delimiter matches its line.
                Some(b) if b < UTF8_CONT_START => {
                    self.advance();
                    delim.push(b as char);
                }
                Some(_) => {
                    let start = self.pos;
                    self.advance();
                    self.push_utf8(&mut delim, start);
                }
            }
        }
        if delim.is_empty() {
            return Err(self.err("empty here-doc delimiter"));
        }
        self.pending_heredocs.push((delim, strip_tabs));
        Ok(Token::HereDoc {
            body: String::new(),
            quoted,
            fd,
            fd_var: None,
        })
    }

    /// Makes a here-doc body that runs into the end of input set
    /// [`Lexer::heredoc_ran_out`] rather than warn, for input that may still
    /// grow, as at the interactive prompt.
    pub const fn hold_unterminated_heredocs(&mut self) {
        self.hold_unterminated = true;
    }

    /// A here-doc body ran into the end of input; see
    /// [`Lexer::hold_unterminated_heredocs`].
    #[must_use]
    pub const fn heredoc_ran_out(&self) -> bool {
        self.heredoc_ran_out
    }

    /// Collects body lines until a line equal to `delim` is found.
    fn read_heredoc_body(&mut self, delim: &str, strip_tabs: bool) -> String {
        let mut body = String::new();
        loop {
            let mut line = String::new();
            let mut at_eof = false;
            loop {
                match self.peek() {
                    None => {
                        at_eof = true;
                        break;
                    }
                    Some(b'\n') => {
                        self.advance();
                        break;
                    }
                    Some(b) if b < UTF8_CONT_START => {
                        line.push(b as char);
                        self.advance();
                    }
                    Some(_) => {
                        let start = self.pos;
                        self.advance();
                        self.push_utf8(&mut line, start);
                    }
                }
            }
            let check = if strip_tabs {
                line.trim_start_matches('\t')
            } else {
                line.as_str()
            };
            if check == delim {
                break;
            }
            // Input ended before the delimiter: like other shells, warn and keep the
            // body. A last line without a newline belongs to it.
            if at_eof {
                if !check.is_empty() {
                    body.push_str(check);
                    body.push('\n');
                }
                if self.hold_unterminated {
                    self.heredoc_ran_out = true;
                } else {
                    crate::errfmt::emit(format!(
                        "warning: here-document delimited by end-of-file (wanted `{delim}`)"
                    ));
                }
                break;
            }
            body.push_str(check);
            body.push('\n');
        }
        body
    }

    /// Called on `<`, `>`, or an `&` followed by `>`.
    fn lex_redir(&mut self, fd: Option<i32>) -> Result<Token, LexError> {
        let kind = match self.advance() {
            Some(b'>') => {
                if self.peek() == Some(b'>') {
                    self.advance();
                    RedirKind::Append
                } else if self.peek() == Some(b'&') {
                    self.advance();
                    RedirKind::OutFd
                } else if self.peek() == Some(b'|') {
                    self.advance();
                    RedirKind::Clobber
                } else {
                    RedirKind::Out
                }
            }
            Some(b'<') => match self.peek() {
                Some(b'<') => {
                    self.advance();
                    if self.peek() == Some(b'<') {
                        self.advance();
                        self.skip_whitespace();
                        let mut s = String::new();
                        self.lex_word_into(&mut s)?;
                        return Ok(Token::HereString {
                            word: s,
                            fd,
                            fd_var: None,
                        });
                    } else if self.peek() == Some(b'-') {
                        self.advance();
                        return self.lex_heredoc(true, fd);
                    }
                    return self.lex_heredoc(false, fd);
                }
                Some(b'&') => {
                    self.advance();
                    RedirKind::InFd
                }
                Some(b'>') => {
                    self.advance();
                    RedirKind::ReadWrite
                }
                _ => RedirKind::In,
            },
            Some(b'&') if self.peek() == Some(b'>') => {
                self.advance();
                if self.peek() == Some(b'>') {
                    self.advance();
                    RedirKind::BothAppend
                } else {
                    RedirKind::BothOut
                }
            }
            _ => return Err(self.err("internal error: lex_redir called on a non-redirection")),
        };
        Ok(Token::Redir(RedirToken {
            kind,
            fd,
            fd_var: None,
        }))
    }

    pub fn lex_word_into(&mut self, buf: &mut String) -> Result<(), LexError> {
        self.lex_word(buf, false).map(drop)
    }

    /// Lexes a word into `buf`. With `arrays`, a word `name=` or `name+=`
    /// followed by `(` is an array assignment, whose items are returned.
    ///
    /// Inside the subscript of an assignment word, `a[i + 1]=v`, blanks and
    /// operators are part of the word, as in bash.
    #[inline]
    fn lex_word(
        &mut self,
        buf: &mut String,
        arrays: bool,
    ) -> Result<Option<Vec<String>>, LexError> {
        loop {
            let next = self.peek();
            match next {
                Some(b'[') if crate::expand::is_name(buf) && self.subscript_assignment_ahead() => {
                    self.lex_group(buf, b'[', b']')?;
                }
                Some(b'(') if arrays && is_array_head(buf) => {
                    return self.lex_array_items().map(Some);
                }
                Some(b'(') if is_extglob_open(buf) => self.lex_group(buf, b'(', b')')?,
                Some(b @ (b'<' | b'>')) if buf.is_empty() && self.peek2() == Some(b'(') => {
                    // `<(cmd)` or `>(cmd)`: a process substitution.
                    buf.push(PROC_SUB);
                    buf.push(b as char);
                    self.advance();
                    self.advance();
                    self.lex_cmd_sub(buf, true)?;
                }
                None
                | Some(
                    b' ' | b'\t' | b'\r' | b'\n' | b';' | b'|' | b'&' | b'(' | b')' | b'<' | b'>',
                ) => break,
                Some(b'#') => {
                    if buf.is_empty() {
                        break;
                    }
                    buf.push('#');
                    self.advance();
                }
                Some(b'\\') => {
                    self.advance();
                    match self.advance() {
                        // Ending the input, it quotes nothing and is kept.
                        None => {
                            buf.push_str("\\\\");
                            break;
                        }
                        Some(b'\n') => {}
                        Some(b) if b < UTF8_CONT_START => {
                            buf.push('\\');
                            buf.push(b as char);
                        }
                        // A multi-byte character: push all of it, not just its lead byte.
                        Some(_) => {
                            buf.push('\\');
                            self.push_utf8(buf, self.pos - 1);
                        }
                    }
                }
                Some(b'\'') => {
                    self.advance();
                    self.lex_single_quoted_word(buf)?;
                }
                Some(b'"') => {
                    self.advance();
                    self.lex_double_quoted(buf, true)?;
                }
                Some(b'$') => {
                    self.advance();
                    self.lex_dollar(buf)?;
                }
                Some(b'`') => {
                    self.advance();
                    self.lex_backtick(buf)?;
                }
                Some(b) if b < UTF8_CONT_START => {
                    if is_marker(b) {
                        buf.push('\\');
                    }
                    buf.push(b as char);
                    self.advance();
                }
                Some(_) => {
                    let start = self.pos;
                    self.advance();
                    self.push_utf8(buf, start);
                }
            }
        }
        Ok(None)
    }

    /// The lexer, counting lines from `line` rather than 1.
    #[must_use]
    pub const fn starting_at_line(mut self, line: usize) -> Self {
        self.line = line;
        self
    }

    /// Moves back to byte `offset`, at `line` and `col`, to lex what follows
    /// again in another way (the inside of `[[ ... ]]`).
    pub const fn rewind(&mut self, offset: usize, line: usize, col: usize) {
        self.pos = offset;
        self.line = line;
        self.col = col;
    }

    /// The next token inside `[[ ... ]]`.
    pub fn cond_token(&mut self) -> Result<CondToken, LexError> {
        loop {
            match self.peek() {
                Some(b' ' | b'\t' | b'\r' | b'\n') => {
                    self.advance();
                }
                Some(b'\\') if self.peek2() == Some(b'\n') => {
                    self.advance();
                    self.advance();
                }
                // Blanks were just skipped, so a `#` starts a word: a comment.
                Some(b'#') => self.skip_comment(),
                _ => break,
            }
        }
        let after = |n: usize| self.src.get(self.pos + n).copied();
        let ends = |b: Option<u8>| {
            b.is_none_or(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b';' | b'&' | b'|' | b')'))
        };
        let (token, len) = match self.peek() {
            None => return Err(self.err_incomplete("unterminated `[[`")),
            Some(b']') if after(1) == Some(b']') && ends(after(2)) => (CondToken::End, 2),
            Some(b'(') => (CondToken::LParen, 1),
            Some(b')') => (CondToken::RParen, 1),
            Some(b'&') if after(1) == Some(b'&') => (CondToken::And, 2),
            Some(b'|') if after(1) == Some(b'|') => (CondToken::Or, 2),
            Some(b'<') => (CondToken::Less, 1),
            Some(b'>') => (CondToken::Greater, 1),
            Some(b'!') if ends(after(1)) => (CondToken::Not, 1),
            _ => {
                let mut buf = String::new();
                self.lex_word(&mut buf, false)?;
                if buf.is_empty() {
                    return Err(self.err("unexpected character in `[[`"));
                }
                return Ok(CondToken::Word(buf));
            }
        };
        for _ in 0..len {
            self.advance();
        }
        Ok(token)
    }

    /// The right side of `=~` inside `[[ ... ]]`: one word, in which `(`,
    /// `)` and `|` belong to the regular expression.
    pub fn cond_regex(&mut self) -> Result<String, LexError> {
        while matches!(self.peek(), Some(b' ' | b'\t')) {
            self.advance();
        }
        let mut buf = String::new();
        let mut depth = 0usize;
        while let Some(b) = self.peek() {
            match b {
                b' ' | b'\t' | b'\r' | b'\n' | b')' if depth == 0 => break,
                b'&' if depth == 0 && self.peek2() == Some(b'&') => break,
                b'(' => depth += 1,
                b')' => depth -= 1,
                b'\'' => {
                    self.advance();
                    self.lex_single_quoted_word(&mut buf)?;
                    continue;
                }
                b'"' => {
                    self.advance();
                    self.lex_double_quoted(&mut buf, true)?;
                    continue;
                }
                b'$' if self.peek2() != Some(b')')
                    && self.peek2().is_some_and(|n| !n.is_ascii_whitespace()) =>
                {
                    self.advance();
                    self.lex_dollar(&mut buf)?;
                    continue;
                }
                b'\\' => {
                    self.advance();
                    buf.push('\\');
                    if let Some(n) = self.peek() {
                        let start = self.pos;
                        self.advance();
                        if n < UTF8_CONT_START {
                            buf.push(n as char);
                        } else {
                            self.push_utf8(&mut buf, start);
                        }
                    }
                    continue;
                }
                _ => {}
            }
            let start = self.pos;
            self.advance();
            if b < UTF8_CONT_START {
                if is_marker(b) {
                    buf.push('\\');
                }
                buf.push(b as char);
            } else {
                self.push_utf8(&mut buf, start);
            }
        }
        Ok(buf)
    }

    /// The rest of a `$'...'` string, after its opening quote: decoded, and
    /// marked as quoted like a single-quoted string.
    fn lex_ansi_c_quoted(&mut self, buf: &mut String) -> Result<(), LexError> {
        let start = self.pos;
        loop {
            match self.advance() {
                None => return Err(self.err_incomplete("unterminated $'...' string")),
                Some(b'\\') => {
                    self.advance();
                }
                Some(b'\'') => break,
                Some(_) => {}
            }
        }
        let raw = crate::bytes::decode(&self.src[start..self.pos - 1]);
        let from = buf.len() + 1;
        buf.push(QUOTE_START);
        buf.push_str(&crate::expand::ansi_c_unescape(&raw));
        buf.push(QUOTE_END);
        escape_markers(buf, from, buf.len() - 1);
        Ok(())
    }

    /// `|`, `||` or `|&`, from the first `|`.
    fn lex_pipe(&mut self) -> Token {
        self.advance();
        match self.peek() {
            Some(b'|') => {
                self.advance();
                Token::OrOr
            }
            Some(b'&') => {
                self.advance();
                Token::PipeAnd
            }
            _ => Token::Pipe,
        }
    }

    /// `;`, `;;`, `;&` or `;;&`, from the first `;`.
    fn lex_semicolon(&mut self) -> Token {
        self.advance();
        let double = self.peek() == Some(b';');
        if double {
            self.advance();
        }
        if self.peek() == Some(b'&') && self.peek2() != Some(b'&') {
            self.advance();
            return if double {
                Token::SemiSemiAmp
            } else {
                Token::SemiAmp
            };
        }
        if double { Token::SemiSemi } else { Token::Semi }
    }

    /// From a `((`: where the `))` that closes it as an arithmetic command
    /// starts. `None` if the parentheses close some other way, as in the
    /// nested subshells `((cd /tmp) && ls)`.
    fn arith_command_end(&self) -> Option<usize> {
        let mut depth = 0usize;
        let mut i = self.pos + 2;
        while let Some(&b) = self.src.get(i) {
            match b {
                b'(' => depth += 1,
                b')' if depth > 0 => depth -= 1,
                b')' => return (self.src.get(i + 1) == Some(&b')')).then_some(i),
                _ => {}
            }
            i += 1;
        }
        None
    }

    /// What follows a `$` in a word: `$'...'`, `$(...)`, `${...}`, or a
    /// parameter name.
    #[inline]
    fn lex_dollar(&mut self, buf: &mut String) -> Result<(), LexError> {
        self.skip_line_continuations();
        match self.peek() {
            Some(b'\'') => {
                self.advance();
                self.lex_ansi_c_quoted(buf)?;
            }
            // A string to translate, which with no message catalog is the
            // string itself, as in bash.
            Some(b'"') => {
                self.advance();
                self.lex_double_quoted(buf, true)?;
            }
            Some(b'(') => {
                self.advance();
                self.lex_cmd_sub(buf, true)?;
            }
            Some(b'{') => {
                self.advance();
                self.lex_param_expand(buf, false, true)?;
            }
            _ => {
                buf.push('$');
                match self.peek() {
                    Some(b'@' | b'*' | b'#' | b'?' | b'-' | b'$' | b'!' | b'0'..=b'9') => {
                        if let Some(b) = self.advance() {
                            buf.push(b as char);
                        }
                    }
                    Some(b'a'..=b'z' | b'A'..=b'Z' | b'_') => {
                        while matches!(
                            self.peek(),
                            Some(b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_')
                        ) {
                            if let Some(b) = self.advance() {
                                buf.push(b as char);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// The character after a backslash, taken whole into `buf`.
    fn push_escaped(&mut self, buf: &mut String) {
        let Some(b) = self.peek() else {
            return;
        };
        let start = self.pos;
        self.advance();
        if b < UTF8_CONT_START {
            buf.push(b as char);
        } else {
            self.push_utf8(buf, start);
        }
    }

    /// A `[...]` subscript of an assignment word (`a[i + 1]=v`) or the
    /// `(...)` of an extended pattern (`@(a|b)`), from its opening bracket:
    /// blanks, operators and nested brackets in it are part of the word, as
    /// in bash, while quotes and expansions are lexed as anywhere else. A
    /// subscript ends at a newline; a pattern goes on to its `)`.
    fn lex_group(&mut self, buf: &mut String, open: u8, close: u8) -> Result<(), LexError> {
        let mut depth = 0usize;
        while let Some(b) = self.peek() {
            match b {
                b'\n' if open == b'[' => break,
                b if b == open => depth += 1,
                b if b == close => depth -= 1,
                b'\'' => {
                    self.advance();
                    self.lex_single_quoted_word(buf)?;
                    continue;
                }
                b'"' => {
                    self.advance();
                    self.lex_double_quoted(buf, true)?;
                    continue;
                }
                b'$' => {
                    self.advance();
                    self.lex_dollar(buf)?;
                    continue;
                }
                b'`' => {
                    self.advance();
                    self.lex_backtick(buf)?;
                    continue;
                }
                // A line continuation is dropped, as everywhere outside quotes.
                b'\\' if self.peek2() == Some(b'\n') => {
                    self.advance();
                    self.advance();
                    continue;
                }
                b'\\' => {
                    buf.push('\\');
                    self.advance();
                    self.push_escaped(buf);
                    continue;
                }
                _ => {}
            }
            let start = self.pos;
            self.advance();
            if b < UTF8_CONT_START {
                if is_marker(b) {
                    buf.push('\\');
                }
                buf.push(b as char);
            } else {
                self.push_utf8(buf, start);
            }
            if depth == 0 {
                return Ok(());
            }
        }
        if open == b'(' {
            return Err(self.err_incomplete("unterminated extended pattern"));
        }
        Ok(())
    }

    /// From a `[` after a name: whether a matching `]` followed by `=` or
    /// `+=` comes before the end of the line, making the word an
    /// assignment to an array element.
    fn subscript_assignment_ahead(&mut self) -> bool {
        let start = self.pos + 1;
        let known = self
            .subscript_closes
            .binary_search_by_key(&start, |&(i, _)| i);
        let close = if let Ok(found) = known {
            self.subscript_closes[found].1
        } else {
            // Behind the lexer: only a rewind asks there, and scans again.
            let passed = self.subscript_closes.partition_point(|&(i, _)| i < start);
            self.subscript_closes.drain(..passed);
            let close = subscript_close_noting(self.src, start, &mut self.subscript_closes);
            self.subscript_closes.sort_unstable_by_key(|&(i, _)| i);
            self.subscript_closes.dedup_by_key(|&mut (i, _)| i);
            close
        };
        close.is_some_and(|close| {
            let rest = &self.src[close + 1..];
            rest.starts_with(b"=") || rest.starts_with(b"+=")
        })
    }

    /// The items of an array assignment, from its `(` to its `)`. They may
    /// span lines and hold comments.
    fn lex_array_items(&mut self) -> Result<Vec<String>, LexError> {
        self.advance();
        let mut items = Vec::new();
        loop {
            match self.peek() {
                Some(b' ' | b'\t' | b'\r' | b'\n') => {
                    self.advance();
                    continue;
                }
                Some(b'\\') if self.peek2() == Some(b'\n') => {
                    self.advance();
                    self.advance();
                    continue;
                }
                Some(b'#') => {
                    self.skip_comment();
                    continue;
                }
                Some(b')') => {
                    self.advance();
                    return Ok(items);
                }
                None => return Err(self.err_incomplete("unterminated array assignment")),
                _ => {}
            }
            let mut item = String::new();
            // `[key]=value`: blanks in the key are part of it.
            if self.peek() == Some(b'[') && self.subscript_assignment_ahead() {
                self.lex_group(&mut item, b'[', b']')?;
            }
            self.lex_word(&mut item, false)?;
            if item.is_empty() {
                return Err(self.err("unexpected character in array assignment"));
            }
            items.push(item);
        }
    }

    /// True when the brace under the cursor is a complete word by itself,
    /// i.e. what follows it delimits a word rather than continuing one.
    fn brace_is_own_word(&self) -> bool {
        matches!(
            self.peek2(),
            None | Some(
                b' ' | b'\t' | b'\r' | b'\n' | b';' | b'|' | b'&' | b'(' | b')' | b'<' | b'>'
            )
        )
    }

    pub fn next_token(&mut self) -> Result<Token, LexError> {
        self.read_due_heredocs();
        self.skip_whitespace();

        match self.peek() {
            None => {
                self.read_pending_heredocs();
                return Ok(Token::Eof);
            }
            Some(b'\n') => {
                self.advance();
                self.bodies_due = true;
                return Ok(Token::Newline);
            }
            Some(b'#') => {
                self.skip_comment();
                return self.next_token();
            }
            Some(b'|') => return Ok(self.lex_pipe()),
            Some(b'&') => {
                if self.peek2() == Some(b'>') {
                    return self.lex_redir(None);
                }
                self.advance();
                return Ok(if self.peek() == Some(b'&') {
                    self.advance();
                    Token::AndAnd
                } else {
                    Token::Ampersand
                });
            }
            Some(b';') => return Ok(self.lex_semicolon()),
            Some(b'(') => {
                if self.peek2() == Some(b'(')
                    && let Some(end) = self.arith_command_end()
                {
                    let text = String::from_utf8_lossy(&self.src[self.pos + 2..end]).into_owned();
                    while self.pos < end + 2 {
                        self.advance();
                    }
                    return Ok(Token::ArithCmd(text));
                }
                self.advance();
                return Ok(Token::LParen);
            }
            Some(b')') => {
                self.advance();
                return Ok(Token::RParen);
            }
            // `{` and `}` are reserved only as a word of their own where a command can
            // start; glued to other text (`a{b}c`) they are part of a word.
            Some(b'{') if self.brace_is_own_word() => {
                self.advance();
                return Ok(Token::LBrace);
            }
            Some(b'}') if self.brace_is_own_word() => {
                self.advance();
                return Ok(Token::RBrace);
            }
            // Reserved only as a word of its own: `!=` and `!x` are words.
            // `!(...)` is an extended pattern.
            Some(b'!') if self.peek2().is_none_or(|b| b != b'(' && ends_word(b)) => {
                self.advance();
                return Ok(Token::Bang);
            }
            Some(b'<' | b'>') if self.peek2() != Some(b'(') => return self.lex_redir(None),
            _ => {}
        }

        let mut buf = String::with_capacity(16);
        if let Some(items) = self.lex_word(&mut buf, true)? {
            return Ok(Token::ArrayAssign(Box::new(ArrayLiteral {
                head: buf,
                items,
            })));
        }

        // Digits are a redirect's fd only if they fit one: like bash, an
        // out-of-range run (`9999999999>f`) is an ordinary word.
        if !buf.is_empty()
            && buf.chars().all(|c| c.is_ascii_digit())
            && matches!(self.peek(), Some(b'<' | b'>'))
            && let Ok(fd) = buf.parse::<i32>()
        {
            return self.lex_redir(Some(fd));
        }
        // `{name}>file`: the shell picks the descriptor and sets `name`.
        if matches!(self.peek(), Some(b'<' | b'>'))
            && let Some(name) = buf.strip_prefix('{').and_then(|b| b.strip_suffix('}'))
            && crate::expand::is_name(name.split_once('[').map_or(name, |(n, _)| n))
            && (!name.contains('[') || name.ends_with(']'))
        {
            let mut token = self.lex_redir(None)?;
            match &mut token {
                Token::Redir(RedirToken { fd_var, .. })
                | Token::HereDoc { fd_var, .. }
                | Token::HereString { fd_var, .. } => *fd_var = Some(name.into()),
                _ => {}
            }
            return Ok(token);
        }

        Ok(keyword_or_word(buf))
    }
}

fn keyword_or_word(buf: String) -> Token {
    match buf.as_str() {
        "if" => Token::If,
        "then" => Token::Then,
        "else" => Token::Else,
        "elif" => Token::Elif,
        "fi" => Token::Fi,
        "for" => Token::For,
        "in" => Token::In,
        "do" => Token::Do,
        "done" => Token::Done,
        "while" => Token::While,
        "until" => Token::Until,
        "case" => Token::Case,
        "esac" => Token::Esac,
        "function" => Token::Function,
        _ => Token::Word(buf),
    }
}

/// `name=` or `name+=`: what may come right before an array assignment's
/// `(`.
fn is_array_head(buf: &str) -> bool {
    buf.strip_suffix('=')
        .map(|n| n.strip_suffix('+').unwrap_or(n))
        .is_some_and(crate::expand::is_name)
}

/// A byte that ends an unquoted word.
const fn ends_word(b: u8) -> bool {
    matches!(
        b,
        b' ' | b'\t' | b'\r' | b'\n' | b';' | b'&' | b'|' | b'(' | b')' | b'<' | b'>'
    )
}

/// A word so far ending in one of `? * + @ !` (not a `$?`, `$*`, ... before
/// it), which a `(` turns into an extended pattern group.
fn is_extglob_open(buf: &str) -> bool {
    let mut rev = buf.chars().rev();
    matches!(rev.next(), Some('?' | '*' | '+' | '@' | '!')) && rev.next() != Some('$')
}

/// Rewrites each marker character in `buf[from..to]`, inside quote markers,
/// as a backslash-escaped character between them.
fn escape_markers(buf: &mut String, from: usize, to: usize) {
    if !buf.as_bytes()[from..to].iter().any(|&b| is_marker(b)) {
        return;
    }
    let mut escaped = String::with_capacity(buf.len() - from + 8);
    for c in buf[from..to].chars() {
        if u8::try_from(c).is_ok_and(is_marker) {
            escaped.push(QUOTE_END);
            escaped.push('\\');
            escaped.push(c);
            escaped.push(QUOTE_START);
        } else {
            escaped.push(c);
        }
    }
    buf.replace_range(from..to, &escaped);
}

/// Where a `case` inside a command substitution is, for [`cmd_sub_len`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum CaseState {
    /// Between `case` and `in`.
    Subject,
    /// In a pattern list, with this many `(` of an extended pattern open.
    Pattern(usize),
    /// In the commands of a case item.
    Body,
}

/// The reserved words that `case` statements in a command substitution
/// are told apart by, so that the `)` ending a pattern is not taken for
/// the substitution's own.
#[derive(Default)]
struct CaseTracker {
    cases: Vec<CaseState>,
    /// At the start of a command, where `case` and `esac` are reserved.
    command_start: bool,
    /// At the start of a pattern, where `(` is optional and `esac` can end
    /// the `case`.
    pattern_start: bool,
}

impl CaseTracker {
    fn in_pattern(&self) -> bool {
        matches!(self.cases.last(), Some(CaseState::Pattern(_)))
    }

    /// A newline, `&` or `|`.
    fn separator(&mut self) {
        self.command_start = true;
        self.pattern_start = self.in_pattern();
    }

    /// A `;`, or with `ends_item` a `;;`, `;&` or `;;&`.
    fn semicolon(&mut self, ends_item: bool) {
        if ends_item && self.cases.last() == Some(&CaseState::Body) {
            self.cases.pop();
            self.cases.push(CaseState::Pattern(0));
            self.pattern_start = true;
        }
        self.command_start = true;
    }

    /// A `(`. False when it belongs to a pattern rather than nesting.
    fn open_paren(&mut self) -> bool {
        let start = std::mem::take(&mut self.pattern_start);
        self.command_start = true;
        match self.cases.last_mut() {
            Some(CaseState::Pattern(open)) => {
                if !start {
                    *open += 1;
                }
                false
            }
            _ => true,
        }
    }

    /// A `)`. False when it belongs to a pattern rather than nesting.
    fn close_paren(&mut self) -> bool {
        self.command_start = true;
        match self.cases.last_mut() {
            Some(CaseState::Pattern(open)) if *open > 0 => *open -= 1,
            Some(state @ CaseState::Pattern(_)) => *state = CaseState::Body,
            _ => return true,
        }
        false
    }

    /// An unquoted word, or the start of one.
    fn word(&mut self, word: &[u8]) {
        let pattern_start = std::mem::take(&mut self.pattern_start);
        match self.cases.last() {
            _ if self.command_start && word == b"case" => self.cases.push(CaseState::Subject),
            Some(CaseState::Subject) if word == b"in" => {
                self.cases.pop();
                self.cases.push(CaseState::Pattern(0));
                self.pattern_start = true;
                self.command_start = false;
                return;
            }
            Some(CaseState::Pattern(0)) if pattern_start && word == b"esac" => {
                self.cases.pop();
            }
            Some(CaseState::Body) if self.command_start && word == b"esac" => {
                self.cases.pop();
            }
            _ => {}
        }
        self.command_start = matches!(
            word,
            b"do"
                | b"done"
                | b"then"
                | b"else"
                | b"elif"
                | b"fi"
                | b"if"
                | b"while"
                | b"until"
                | b"{"
                | b"}"
                | b"!"
                | b"time"
                | b"esac"
        );
    }

    /// Anything else.
    const fn other(&mut self) {
        self.command_start = false;
        self.pattern_start = false;
    }
}

/// The length of the unquoted text at `s[i]`, told to `cases`; `word_start`
/// says whether it starts a word.
fn plain_text(s: &[u8], i: usize, word_start: bool, cases: &mut CaseTracker) -> usize {
    let len = s[i..]
        .iter()
        .position(|c| b" \t\n;&|()<>'\"`\\$".contains(c))
        .unwrap_or(s.len() - i);
    // Only a whole word can be a reserved one: not `case` in `case'{'in`,
    // which goes on past the quote.
    let goes_on = s.get(i + len).is_some_and(|c| b"'\"`\\$".contains(c));
    if word_start && !goes_on {
        cases.word(&s[i..i + len]);
    } else {
        cases.other();
    }
    len
}

/// The length of the inside of a `$(...)` whose text after the `$(` is
/// `s`: the offset of the `)` that closes it, or `None` if none does.
///
/// Quoted text, escapes, comments and nested expansions are skipped, and
/// the `)` ending a `case` pattern does not close it.
#[must_use]
pub fn cmd_sub_len(s: &[u8]) -> Option<usize> {
    if crate::sys::stack_exhausted() {
        return None;
    }
    let mut i = 0;
    let mut depth = 0usize;
    let mut cases = CaseTracker {
        command_start: true,
        ..CaseTracker::default()
    };
    // Between words, where a `#` starts a comment.
    let mut word_start = true;
    // Here-documents whose bodies start after the next newline.
    let mut heredocs: Vec<(Vec<u8>, bool)> = Vec::new();
    while let Some(&b) = s.get(i) {
        match b {
            b' ' | b'\t' => {}
            b'\n' => {
                for (delim, strip_tabs) in std::mem::take(&mut heredocs) {
                    i = heredoc_body_end(s, i + 1, &delim, strip_tabs)? - 1;
                }
                cases.separator();
            }
            b'<' if s[i..].starts_with(b"<<<") => {
                cases.other();
                i += 3;
                continue;
            }
            b'<' if s.get(i + 1) == Some(&b'<') => {
                let (delim, strip_tabs, end) = heredoc_delimiter(s, i + 2);
                heredocs.push((delim, strip_tabs));
                cases.other();
                i = end;
                continue;
            }
            b'&' | b'|' => cases.separator(),
            b';' => {
                let ends_item = matches!(s.get(i + 1), Some(b';' | b'&'));
                if ends_item {
                    i += 1;
                    if s.get(i + 1) == Some(&b'&') {
                        i += 1;
                    }
                }
                cases.semicolon(ends_item);
            }
            b'(' if cases.command_start && s.get(i + 1) == Some(&b'(') => {
                if let Some(end) = arith_end(s, i + 2) {
                    cases.other();
                    i = end;
                    word_start = false;
                    continue;
                }
                cases.open_paren();
                depth += 1;
            }
            // A process substitution is read whole, here-documents and all,
            // as the lexer reads it, and the word goes on after its `)`.
            b'(' if i > 0 && matches!(s[i - 1], b'<' | b'>') => {
                cases.other();
                i += 1 + dollar_paren_len(&s[i + 1..])? + 1;
                word_start = false;
                continue;
            }
            b'(' => {
                if cases.open_paren() {
                    depth += 1;
                }
            }
            b')' => {
                if cases.close_paren() {
                    if depth == 0 {
                        return Some(i);
                    }
                    depth -= 1;
                }
            }
            b'#' if word_start => {
                while s.get(i + 1).is_some_and(|&c| c != b'\n') {
                    i += 1;
                }
            }
            b'<' | b'>' => cases.other(),
            b'\\' | b'\'' | b'"' | b'`' | b'$' => {
                cases.other();
                i = skip_quoted(s, i, false)?;
                word_start = false;
                continue;
            }
            _ => {
                i += plain_text(s, i, word_start, &mut cases);
                word_start = false;
                continue;
            }
        }
        word_start = true;
        i += 1;
    }
    None
}

/// The length of the inside of a `${...}` whose text after the `${` is
/// `s`: the offset of the `}` that closes it, or `None` if none does.
/// Inside double quotes (`in_dquotes`), a `'` in it is an ordinary
/// character.
#[must_use]
pub fn param_len(s: &[u8], in_dquotes: bool) -> Option<usize> {
    skip_braces(s, 0, in_dquotes).map(|end| end - 1)
}

/// The offset just past the quoted string or expansion that starts at
/// `s[i]` in unquoted text, or `None` if nothing ends it.
#[must_use]
pub fn quoted_end(s: &[u8], i: usize) -> Option<usize> {
    skip_quoted(s, i, false)
}

/// The offset just past the escape, quoted string or expansion starting at
/// `s[i]` (a `\\`, quote, backquote or `$`), inside double quotes or not.
fn skip_quoted(s: &[u8], i: usize, in_dquotes: bool) -> Option<usize> {
    match s[i] {
        b'\\' => Some(i + 2),
        b'\'' if !in_dquotes => skip_past(s, i + 1, b'\''),
        b'"' => skip_double_quoted(s, i + 1),
        b'`' => skip_backtick(s, i + 1),
        b'$' => skip_dollar(s, i + 1, in_dquotes),
        _ => Some(i + 1),
    }
}

/// Past what the `$` before `s[i]` starts, read as [`Lexer::lex_dollar`]
/// reads it: after any line continuations, a `$(...)`, `${...}`, `$'...'`
/// or `$$`. A `$` before anything else starts nothing.
fn skip_dollar(s: &[u8], mut i: usize, in_dquotes: bool) -> Option<usize> {
    while s.get(i..i + 2) == Some(b"\\\n") {
        i += 2;
    }
    match s.get(i) {
        Some(b'(') => Some(i + 1 + dollar_paren_len(&s[i + 1..])? + 1),
        Some(b'{') => skip_braces(s, i + 1, in_dquotes),
        Some(b'\'') if !in_dquotes => skip_ansi_c_quoted(s, i + 1),
        Some(b'$') => Some(i + 1),
        _ => Some(i),
    }
}

/// Past the `'` closing a `$'...'` whose text starts at `s[i]`, where a
/// backslash escapes the byte after it.
fn skip_ansi_c_quoted(s: &[u8], mut i: usize) -> Option<usize> {
    loop {
        match *s.get(i)? {
            b'\'' => return Some(i + 1),
            b'\\' => i += 2,
            _ => i += 1,
        }
    }
}

/// The length of the inside of a `$(...)` or `$((...))` whose text after
/// the `$(` is `s`: the offset of the `)` that closes it. An arithmetic
/// expansion is one when its parentheses end in `))`, read no further than
/// one byte past where the command substitution would end: counting
/// parentheses only, it would read on through the text after it.
#[must_use]
pub fn dollar_paren_len(s: &[u8]) -> Option<usize> {
    let cmd = cmd_sub_len(s);
    if s.first() == Some(&b'(') {
        let limit = cmd.map_or(s.len(), |close| (close + 2).min(s.len()));
        if let Some(end) = arith_end(&s[..limit], 1) {
            return Some(end - 1);
        }
    }
    cmd
}

/// Pushes `text`, the source of a `$(...)` or `${...}`, onto `buf`. In a word
/// (`marked`), its marker bytes are escaped as everywhere in a word: brace
/// expansion can make its text plain word text (`{,$}${x}`). The parser
/// removes the backslashes again.
fn push_source(buf: &mut String, text: &str, marked: bool) {
    if !marked || !text.bytes().any(is_marker) {
        return buf.push_str(text);
    }
    for c in text.chars() {
        if u8::try_from(c).is_ok_and(is_marker) {
            buf.push('\\');
        }
        buf.push(c);
    }
}

/// The source of `text`, from a `$(...)` or `${...}` of a lexed word, as
/// [`push_source`] had it: the backslash before each marker byte dropped.
#[must_use]
fn unescape_markers(text: &str) -> Cow<'_, str> {
    let b = text.as_bytes();
    let escapes_marker = |i: usize| b[i] == b'\\' && b.get(i + 1).is_some_and(|&m| is_marker(m));
    if !b.iter().any(|&m| is_marker(m)) {
        return Cow::Borrowed(text);
    }
    let mut out = Vec::with_capacity(b.len());
    out.extend((0..b.len()).filter(|&i| !escapes_marker(i)).map(|i| b[i]));
    // Only ASCII backslashes were taken out, so the text is still UTF-8.
    Cow::Owned(String::from_utf8(out).unwrap_or_default())
}

/// The `$(...)` or `${...}` whose opening bracket is at `raw[open]`, in a
/// lexed word: the offset of its closing bracket, and its source from
/// bracket to bracket (see [`unescape_markers`]). It is measured on that
/// source, which [`dollar_paren_len`] and [`param_len`] read: here-document
/// delimiters, say, are compared as written.
#[must_use]
pub fn substitution(raw: &str, open: usize, in_dquotes: bool) -> Option<(usize, Cow<'_, str>)> {
    let measure = |s: &[u8]| {
        if raw.as_bytes()[open] == b'{' {
            param_len(s, in_dquotes)
        } else {
            dollar_paren_len(s)
        }
    };
    let rest = &raw.as_bytes()[open + 1..];
    // Both scans decide at the bracket they end on, so up to there text with
    // no marker in it reads as its source does.
    if let Some(len) = measure(rest)
        && !rest[..len].iter().any(|&b| is_marker(b))
    {
        let close = open + 1 + len;
        return Some((close, Cow::Borrowed(&raw[open..=close])));
    }
    let source = unescape_markers(&raw[open + 1..]);
    let len = measure(source.as_bytes())?;
    // Back from the source to `raw`, past the backslashes taken out.
    let mut i = 0;
    for _ in 0..len {
        if rest[i] == b'\\' && rest.get(i + 1).is_some_and(|&m| is_marker(m)) {
            i += 1;
        }
        i += 1;
    }
    let text = format!("{}{}", char::from(raw.as_bytes()[open]), &source[..=len]);
    Some((open + 1 + i, Cow::Owned(text)))
}

/// Source text that lexes back to `raw`, a word as [`Lexer`] gives it: the
/// lexer's changes undone. Quoted text, between quote markers, is quoted
/// again; the backslashes put before marker characters inside double
/// quotes, `$(...)` and `${...}` are dropped; and a process substitution
/// is written as one. The rest of a lexed word is its source as written.
#[must_use]
pub fn unlex_word(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 8);
    let b = raw.as_bytes();
    let mut i = 0;
    if let Some(&op @ (b'<' | b'>')) = b.get(1)
        && b[0] == PROC_SUB as u8
        && b.get(2..4) == Some(b"$(")
    {
        out.push(op as char);
        let mut sub = String::new();
        i = unlex_dollar(&mut sub, raw, 2, false);
        // `(...)` without the `$` of the `$(...)` it was lexed as.
        out.push_str(&sub[1..]);
    }
    while i < b.len() {
        i = match b[i] {
            QUOTE_START_BYTE => {
                let end = raw[i + 1..]
                    .find(QUOTE_END)
                    .map_or(raw.len(), |n| i + 1 + n);
                push_quoted(&mut out, &raw[i + 1..end]);
                end + 1
            }
            b'"' => unlex_double_quoted(&mut out, raw, i),
            b'$' => unlex_dollar(&mut out, raw, i, false),
            b'`' => copy_backticks(&mut out, raw, i),
            // A backslash and what it escapes, a marker included, are kept.
            b'\\' => copy_escaped(&mut out, raw, i),
            _ => copy_plain(&mut out, raw, i, |b| {
                matches!(b, QUOTE_START_BYTE | b'"' | b'$' | b'`' | b'\\')
            }),
        };
    }
    out
}

/// Copies `raw` from byte `i` up to the next byte that is `special`, all of
/// them ASCII, returning where it stops.
fn copy_plain(out: &mut String, raw: &str, i: usize, special: impl Fn(u8) -> bool) -> usize {
    let end = raw.as_bytes()[i..]
        .iter()
        .position(|&b| special(b))
        .map_or(raw.len(), |n| i + n);
    out.push_str(&raw[i..end]);
    end
}

/// Copies the backslash at `raw[i]` and the character it escapes, returning
/// where they end.
fn copy_escaped(out: &mut String, raw: &str, i: usize) -> usize {
    let end = i + 1 + raw[i + 1..].chars().next().map_or(0, char::len_utf8);
    out.push_str(&raw[i..end]);
    end
}

/// `text` in single quotes, or where it holds one, in `$'...'`, which a
/// NUL would end early: text with a `'` came from `$'...'`, so has none.
/// Its `'` is written `\x27`, not `\'`, which scanners skipping quoted text
/// (see [`subscript_close`]) would take for its end.
fn push_quoted(out: &mut String, text: &str) {
    if !text.contains('\'') {
        out.push('\'');
        out.push_str(text);
        out.push('\'');
        return;
    }
    out.push_str("$'");
    for c in text.chars() {
        match c {
            '\'' => out.push_str("\\x27"),
            '\\' => out.push_str("\\\\"),
            c => out.push(c),
        }
    }
    out.push('\'');
}

/// The `"..."` of a lexed word at byte `i`, unlexed; returns where it ends.
fn unlex_double_quoted(out: &mut String, raw: &str, mut i: usize) -> usize {
    let b = raw.as_bytes();
    out.push('"');
    i += 1;
    while i < b.len() {
        i = match b[i] {
            b'"' => {
                out.push('"');
                return i + 1;
            }
            b'\\' if b.get(i + 1).is_some_and(|&m| is_marker(m)) => {
                out.push(char::from(b[i + 1]));
                i + 2
            }
            b'\\' => copy_escaped(out, raw, i),
            b'`' => copy_backticks(out, raw, i),
            b'$' => unlex_dollar(out, raw, i, true),
            _ => copy_plain(out, raw, i, |b| matches!(b, b'"' | b'\\' | b'`' | b'$')),
        };
    }
    i
}

/// The `$` of a lexed word at byte `i`, with the `$(...)`, `${...}` or
/// special parameter it starts, unlexed; returns where that ends.
fn unlex_dollar(out: &mut String, raw: &str, i: usize, in_dquotes: bool) -> usize {
    match raw.as_bytes().get(i + 1) {
        Some(b'(' | b'{') => {
            let Some((close, source)) = substitution(raw, i + 1, in_dquotes) else {
                out.push('$');
                return i + 1;
            };
            out.push('$');
            out.push_str(&source);
            close + 1
        }
        // `$$` and the like are one parameter, so `$${x}` starts no `${`.
        Some(b'@' | b'*' | b'#' | b'?' | b'-' | b'$' | b'!' | b'0'..=b'9') => {
            out.push_str(&raw[i..i + 2]);
            i + 2
        }
        _ => {
            out.push('$');
            i + 1
        }
    }
}

/// The backtick substitution of a lexed word at byte `i`, as it is;
/// returns where it ends.
fn copy_backticks(out: &mut String, raw: &str, mut i: usize) -> usize {
    let b = raw.as_bytes();
    out.push('`');
    i += 1;
    while i < b.len() {
        i = match b[i] {
            b'`' => {
                out.push('`');
                return i + 1;
            }
            b'\\' => copy_escaped(out, raw, i),
            _ => copy_plain(out, raw, i, |b| matches!(b, b'`' | b'\\')),
        };
    }
    i
}

/// The offset of the `]` closing a subscript whose inside starts at
/// `s[i]`, read as [`Lexer::lex_group`] reads it: quotes, escapes and
/// substitutions are skipped whole, and a newline outside them ends it.
#[must_use]
pub fn subscript_close(s: &[u8], i: usize) -> Option<usize> {
    subscript_close_noting(s, i, &mut Vec::new())
}

/// [`subscript_close`], noting in `closes` its answer from just past each
/// `[` it crosses: the same scan, started there, ends at the same place.
fn subscript_close_noting(
    s: &[u8],
    start: usize,
    closes: &mut Vec<(usize, Option<usize>)>,
) -> Option<usize> {
    let mut open: Vec<usize> = Vec::new();
    let mut i = start;
    let found = loop {
        let Some(&b) = s.get(i) else { break None };
        match b {
            b'\n' => break None,
            b'\\' | b'\'' | b'"' | b'$' | b'`' => {
                match skip_quoted(s, i, false) {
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
    (delim, strip_tabs, i)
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

/// Whether `s`, the text after a `$((`, is an arithmetic expression that
/// its last `))` closes, rather than a command substitution.
#[must_use]
pub fn is_arith(s: &[u8]) -> bool {
    arith_end(s, 0) == Some(s.len())
}

/// The offset just past the `))` closing an arithmetic expression whose
/// inside starts at `i`, read as the lexer reads one: counting parentheses
/// only. `None` when the parentheses do not end in `))`, as in `$((a) )`,
/// which is a command substitution instead.
fn arith_end(s: &[u8], mut i: usize) -> Option<usize> {
    let mut depth = 0usize;
    loop {
        match *s.get(i)? {
            b'(' => depth += 1,
            b')' if depth > 0 => depth -= 1,
            b')' => return (s.get(i + 1) == Some(&b')')).then_some(i + 2),
            _ => {}
        }
        i += 1;
    }
}

/// The offset just past the next `close` in `s` from `i`.
fn skip_past(s: &[u8], i: usize, close: u8) -> Option<usize> {
    s.get(i..)?
        .iter()
        .position(|&c| c == close)
        .map(|n| i + n + 1)
}

/// The offset just past the `"` closing a double-quoted string whose
/// inside starts at `i`.
fn skip_double_quoted(s: &[u8], mut i: usize) -> Option<usize> {
    loop {
        match *s.get(i)? {
            b'"' => return Some(i + 1),
            b'\\' | b'`' | b'$' => i = skip_quoted(s, i, true)?,
            _ => i += 1,
        }
    }
}

/// The offset just past the backquote closing a command substitution whose
/// inside starts at `i`.
fn skip_backtick(s: &[u8], mut i: usize) -> Option<usize> {
    loop {
        match *s.get(i)? {
            b'`' => return Some(i + 1),
            b'\\' => i += 2,
            _ => i += 1,
        }
    }
}

/// The offset just past the `}` closing a `${...}` whose inside starts at
/// `i`.
fn skip_braces(s: &[u8], mut i: usize, in_dquotes: bool) -> Option<usize> {
    let mut depth = 0usize;
    loop {
        match *s.get(i)? {
            b'}' if depth == 0 => return Some(i + 1),
            b'}' => {
                depth -= 1;
                i += 1;
            }
            b'{' => {
                depth += 1;
                i += 1;
            }
            b'\\' | b'\'' | b'"' | b'`' | b'$' => i = skip_quoted(s, i, in_dquotes)?,
            _ => i += 1,
        }
    }
}
