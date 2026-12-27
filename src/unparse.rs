//! Turning commands back into source text, for `declare -f`.
//!
//! The output parses back to the same commands, though not always to the
//! same text: quoting is re-chosen (single quotes wherever nothing inside
//! expands), and layout follows one fixed style.

use std::fmt::Write as _;

use crate::ast::{
    AndOrList, AndOrOp, AssignValue, CaseClause, CaseEnd, Command, CondExpr, IfClause, Pipeline,
    Redirect, RedirectKind, SimpleCmd, TimeFormat, Word,
};
use crate::expand::{find_unnested, is_name, shell_quote_always};
use crate::lexer::{Lexer, Token, subscript_close};
use crate::parser::DECLARATION_COMMANDS;

/// The definition of function `name`, laid out as bash prints it.
#[must_use]
pub fn function(name: &str, body: &Command) -> String {
    let mut p = Printer::default();
    p.out.push_str(name);
    p.out.push_str(" () ");
    p.newline();
    p.command(body);
    p.finish()
}

#[derive(Default)]
struct Printer {
    out: String,
    indent: usize,
    /// Here-document bodies to write once the current line ends.
    pending: Vec<(String, String)>,
}

impl Printer {
    fn finish(self) -> String {
        self.finish_with_heredoc_end().0
    }

    /// The text, and whether it ends with a here-document's delimiter line,
    /// after which a newline must come.
    fn finish_with_heredoc_end(mut self) -> (String, bool) {
        let heredoc_end = !self.pending.is_empty();
        if heredoc_end {
            self.out.push('\n');
            self.flush_heredocs();
        }
        while self.out.ends_with([' ', '\n']) {
            self.out.pop();
        }
        (self.out, heredoc_end)
    }

    fn newline(&mut self) {
        self.out.push('\n');
        self.flush_heredocs();
        for _ in 0..self.indent {
            self.out.push_str("    ");
        }
    }

    fn flush_heredocs(&mut self) {
        for (body, delim) in std::mem::take(&mut self.pending) {
            self.out.push_str(&body);
            if !body.is_empty() && !body.ends_with('\n') {
                self.out.push('\n');
            }
            self.out.push_str(&delim);
            self.out.push('\n');
        }
    }

    /// A list of commands, one per line, at one deeper indent.
    fn block(&mut self, list: &[AndOrList]) {
        self.indent += 1;
        for aol in list {
            self.newline();
            self.and_or(aol);
        }
        self.indent -= 1;
        self.newline();
    }

    /// A list on one line, as in a condition: `a; b`.
    fn inline(&mut self, list: &[AndOrList]) {
        for (i, aol) in list.iter().enumerate() {
            if i > 0 {
                // `&` already ends the one before: `a &; b` does not parse.
                self.out
                    .push_str(if list[i - 1].is_async { " " } else { "; " });
            }
            self.and_or(aol);
        }
    }

    fn and_or(&mut self, aol: &AndOrList) {
        for item in &aol.items {
            self.pipeline(&item.command);
            match item.op {
                Some(AndOrOp::And) => self.out.push_str(" && "),
                Some(AndOrOp::Or) => self.out.push_str(" || "),
                None => {}
            }
        }
        if aol.is_async {
            self.out.push_str(" &");
        }
    }

    fn pipeline(&mut self, pipeline: &Pipeline) {
        match pipeline.timed {
            Some(TimeFormat::Default) => self.out.push_str("time "),
            Some(TimeFormat::Posix) => self.out.push_str("time -p "),
            None => {}
        }
        if pipeline.negated {
            self.out.push_str("! ");
        }
        for (i, command) in pipeline.commands.iter().enumerate() {
            if i > 0 {
                self.out.push_str(" | ");
            }
            self.command(command);
        }
    }

    fn command(&mut self, command: &Command) {
        match command {
            Command::Simple(sc) => self.simple(sc, false),
            Command::Pipeline(p) => self.pipeline(p),
            Command::If(ic) => self.if_clause(ic),
            Command::For(fc) | Command::Select(fc) => {
                self.out.push_str(if matches!(command, Command::For(_)) {
                    "for "
                } else {
                    "select "
                });
                self.out.push_str(&fc.var);
                self.out.push_str(" in");
                for item in &fc.items {
                    self.out.push(' ');
                    let text = word(item);
                    self.out.push_str(&text);
                }
                self.out.push_str("; do");
                self.block(&fc.body);
                self.out.push_str("done");
            }
            Command::ArithFor(fc) => {
                let _ = write!(
                    self.out,
                    "for (({}; {}; {})); do",
                    fc.init.trim(),
                    fc.condition.trim(),
                    fc.step.trim()
                );
                self.block(&fc.body);
                self.out.push_str("done");
            }
            Command::While(wc) => {
                self.out
                    .push_str(if wc.until { "until " } else { "while " });
                self.inline(&wc.condition);
                self.out.push_str("; do");
                self.block(&wc.body);
                self.out.push_str("done");
            }
            Command::Case(cc) => self.case_clause(cc),
            Command::FunctionDef(fd) => {
                self.out.push_str(&fd.name);
                self.out.push_str(" () ");
                self.newline();
                self.command(&fd.body);
            }
            Command::Group(gc) => {
                self.out.push_str(if gc.subshell { "(" } else { "{ " });
                self.block(&gc.body);
                self.out.push_str(if gc.subshell { ")" } else { "}" });
            }
            Command::Redirected(inner, redirects) => {
                self.command(inner);
                self.redirects(redirects);
            }
            Command::Arith(expr) => {
                self.out.push_str("((");
                self.out.push_str(expr);
                self.out.push_str("))");
            }
            Command::Coproc(name, body) => {
                self.out.push_str("coproc ");
                if takes_coproc_name(body) {
                    self.out.push_str(name);
                    self.out.push(' ');
                } else if let Command::FunctionDef(_) = **body {
                    // `coproc f ()` would be a coprocess named `f`.
                    self.out.push_str("function ");
                }
                if let Command::Simple(sc) = &**body {
                    self.simple(sc, true);
                } else {
                    self.command(body);
                }
            }
            Command::Cond(expr) => {
                self.out.push_str("[[ ");
                self.out.push_str(&cond(expr));
                self.out.push_str(" ]]");
            }
        }
    }

    fn if_clause(&mut self, ic: &IfClause) {
        self.out.push_str("if ");
        self.inline(&ic.condition);
        self.out.push_str("; then");
        self.block(&ic.then_body);
        for (condition, body) in &ic.elif_clauses {
            self.out.push_str("elif ");
            self.inline(condition);
            self.out.push_str("; then");
            self.block(body);
        }
        if let Some(body) = &ic.else_body {
            self.out.push_str("else");
            self.block(body);
        }
        self.out.push_str("fi");
    }

    fn case_clause(&mut self, cc: &CaseClause) {
        self.out.push_str("case ");
        self.out.push_str(&word(&cc.word));
        self.out.push_str(" in");
        self.indent += 1;
        for arm in &cc.arms {
            self.newline();
            let patterns: Vec<String> = arm.patterns.iter().map(word).collect();
            self.out.push_str(&patterns.join(" | "));
            self.out.push(')');
            self.block(&arm.body);
            self.out.push_str(match arm.end {
                CaseEnd::Break => ";;",
                CaseEnd::FallThrough => ";&",
                CaseEnd::Continue => ";;&",
            });
        }
        self.indent -= 1;
        self.newline();
        self.out.push_str("esac");
    }

    /// A simple command; `coproc` says whether it is the body of one.
    fn simple(&mut self, sc: &SimpleCmd, coproc: bool) {
        // As in the parser, assignment words are read before the command
        // name, and after it when it is a declaration command.
        let mut assigning = true;
        let mut named = false;
        let mut words = Vec::with_capacity(sc.words.len());
        for w in &sc.words {
            let mut text = word(w);
            // A brace word as written is never read as an assignment.
            if !matches!(w, Word::Assign(_) | Word::Braced(_)) {
                // A plain word shaped like an assignment, where one is read,
                // would be read as one. Quoting its name keeps it plain.
                if assigning && assignment_shaped(&text) {
                    text = WordPrinter::print(w, Extra::Name);
                }
                if !named {
                    named = true;
                    assigning = assigning && DECLARATION_COMMANDS.contains(&text.as_str());
                }
            }
            words.push(text);
        }
        // A command named like a reserved word was quoted to be one, or came
        // after a redirection, which is printed last. So did a `-p` after
        // `time`, and a reserved word after what would be a coprocess's name.
        for (i, word) in words.iter_mut().enumerate().take(1 + usize::from(coproc)) {
            if RESERVED.contains(&word.as_str()) || (i == 0 && word == "-p") {
                *word = shell_quote_always(word);
            }
        }
        self.out.push_str(&words.join(" "));
        self.redirects(&sc.redirects);
    }

    fn redirects(&mut self, redirects: &[Redirect]) {
        for r in redirects {
            let target = word(&r.target);
            // `{name}>`: the descriptor is picked when it runs.
            let fd_prefix = |default| {
                r.fd_var
                    .as_ref()
                    .map_or_else(|| fd_prefix(r.fd, default), |name| format!("{{{name}}}"))
            };
            let op = match &r.kind {
                RedirectKind::Out => format!("{}>", fd_prefix(1)),
                RedirectKind::Clobber => format!("{}>|", fd_prefix(1)),
                RedirectKind::Append => format!("{}>>", fd_prefix(1)),
                RedirectKind::In => format!("{}<", fd_prefix(0)),
                RedirectKind::ReadWrite => format!("{}<>", fd_prefix(0)),
                RedirectKind::Dup if r.fd == 0 => format!("{}<&", fd_prefix(0)),
                RedirectKind::Dup => format!("{}>&", fd_prefix(1)),
                RedirectKind::Both { append: false } => "&>".to_owned(),
                RedirectKind::Both { append: true } => "&>>".to_owned(),
                RedirectKind::HereString => format!("{}<<<", fd_prefix(0)),
                RedirectKind::HereDoc { raw_body, quoted } => {
                    let delim = heredoc_delimiter(raw_body);
                    let shown = if *quoted {
                        format!("'{delim}'")
                    } else {
                        delim.clone()
                    };
                    let _ = write!(self.out, " {}<<{shown}", fd_prefix(0));
                    self.pending.push((raw_body.clone(), delim));
                    continue;
                }
            };
            self.out.push(' ');
            self.out.push_str(&op);
            // A process substitution right after the operator would join
            // it: `< <(cmd)` is not `<<(cmd)`.
            if target.starts_with(['<', '>']) {
                self.out.push(' ');
            }
            self.out.push_str(&target);
        }
    }
}

/// Whether `coproc name` can come before `body`. Before any other command,
/// the name would be read as the command.
fn takes_coproc_name(body: &Command) -> bool {
    match body {
        Command::Redirected(inner, _) => takes_coproc_name(inner),
        Command::Simple(_)
        | Command::Pipeline(_)
        | Command::Select(_)
        | Command::Cond(_)
        | Command::Coproc(..)
        | Command::FunctionDef(_) => false,
        Command::If(_)
        | Command::For(_)
        | Command::ArithFor(_)
        | Command::While(_)
        | Command::Case(_)
        | Command::Group(_)
        | Command::Arith(_) => true,
    }
}

/// The words that are reserved at the start of a command.
pub const RESERVED: [&str; 22] = [
    "!", "[[", "]]", "{", "}", "case", "coproc", "do", "done", "elif", "else", "esac", "fi", "for",
    "function", "if", "in", "select", "then", "time", "until", "while",
];

/// `fd` before a redirection operator, left out when it is the default.
fn fd_prefix(fd: i32, default: i32) -> String {
    if fd == default {
        String::new()
    } else {
        fd.to_string()
    }
}

/// A here-document delimiter that no line of `body` equals.
fn heredoc_delimiter(body: &str) -> String {
    let mut delim = "EOF".to_owned();
    while body.lines().any(|l| l == delim) {
        delim.push('_');
    }
    delim
}

/// A word as source text.
pub(crate) fn word(w: &Word) -> String {
    // A brace word is printed as the lexer read it, so that it reads back
    // the same, its expansion and all.
    if let Word::Braced(b) = w {
        let text = crate::lexer::unlex_word(&b.raw);
        return match left_open(&text) {
            Some(name) => format!("{name}\\{}", &text[name.len()..]),
            None => text,
        };
    }
    let text = WordPrinter::print(w, Extra::Nothing);
    if left_open(&text).is_some() {
        WordPrinter::print(w, Extra::Name)
    } else {
        text
    }
}

/// The name of `text` that starts `name[` with no `]` to close it, which
/// reads on past the end of the word, as the subscript of an assignment if
/// a `]=` comes later on the line. Quoting the name or the `[` stops that,
/// and changes nothing else.
fn left_open(text: &str) -> Option<&str> {
    let (name, rest) = text.split_once('[')?;
    (is_name(name) && subscript_close(rest.as_bytes()).is_none()).then_some(name)
}

/// Whether `text` may be read as an assignment word: a name, then `=`,
/// `+=`, or a `[` with an `=` anywhere after it. This is looser than the
/// parser's test, whose subscript rules quoting can change, and quoting a
/// name that did not need it changes nothing.
fn assignment_shaped(text: &str) -> bool {
    let name_end = text
        .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .unwrap_or(text.len());
    let rest = &text[name_end..];
    is_name(&text[..name_end])
        && (rest.starts_with('=')
            || rest.starts_with("+=")
            || (rest.starts_with('[') && rest.contains('=')))
}

/// `[index]` as source text, for an assignment or an array item.
fn subscript(index: &Word) -> String {
    let text = format!("[{}]", word(index));
    // The lexer and the parser each find the subscript's end their own way,
    // skipping quoted text and nesting, and the word is no assignment unless
    // both end it at its `]`. The lexer may look on past the word, so its
    // end is checked here, and the parser's on what the lexer makes of it.
    // Failing either, quoting every bracket and brace of the index leaves
    // nothing to count.
    let lexer_ends = subscript_close(&text.as_bytes()[1..]) == Some(text.len() - 2);
    let parser_ends = || {
        let raw = lexed_item(&format!("{text}="))?;
        Some(find_unnested(&raw[1..], |c| c == ']')? + "[]=".len() == raw.len())
    };
    if lexer_ends && parser_ends() == Some(true) {
        text
    } else {
        format!("[{}]", WordPrinter::print(index, Extra::Brackets))
    }
}

/// An array item with no index as source text.
fn plain_item(value: &Word) -> String {
    let text = word(value);
    // Text that reads as `[index]=value` would give the item an index, and
    // a `[` that nothing in the item closes reads on past it, as far as a
    // `]=` later on the line.
    let opens = text
        .strip_prefix('[')
        .is_some_and(|rest| subscript_close(rest.as_bytes()).is_none());
    if !opens && !is_indexed(&text) {
        return text;
    }
    // A brace word is printed as it was lexed, so only its `[` is quoted.
    if let Word::Braced(_) = value {
        format!("\\{text}")
    } else {
        WordPrinter::print(value, Extra::Brackets)
    }
}

/// Whether array item `text` reads back as `[index]=value`.
fn is_indexed(text: &str) -> bool {
    lexed_item(text).is_some_and(|raw| {
        raw.strip_prefix('[').is_some_and(|inner| {
            find_unnested(inner, |c| c == ']').is_some_and(|close| {
                let after = &inner[close + 1..];
                after.starts_with('=') || after.starts_with("+=")
            })
        })
    })
}

/// The array item `text` as the lexer reads it, if it is one item.
fn lexed_item(text: &str) -> Option<String> {
    let Token::ArrayAssign(array) = Lexer::new(&format!("x=({text})")).next_token().ok()? else {
        return None;
    };
    <[String; 1]>::try_from(array.items).ok().map(|[item]| item)
}

/// What a word is printed with quoted beyond what its own text needs, so
/// that the lexer reads it back as the same word.
#[derive(Default, Clone, Copy)]
enum Extra {
    #[default]
    Nothing,
    /// The name the word starts with (see [`word`] and
    /// [`Printer::simple`]).
    Name,
    /// Every literal `[`, `]` and `}`, beside the `{` always quoted (see
    /// [`subscript`]).
    Brackets,
    /// Nothing that the lexer reads back the same bare: the pattern or
    /// regex of `[[ ]]`, where quoting would make `(`, `|`, `*` or `{2}`
    /// match themselves.
    Pattern,
}

/// Prints a word, putting its neighbouring single-quoted parts in one pair
/// of quotes.
#[derive(Default)]
struct WordPrinter {
    out: String,
    /// Text waiting to be written in single quotes.
    quoted: Option<String>,
    /// What is still to be quoted beyond what the text needs.
    extra: Extra,
    /// `out` ends in a `$` that is not quoted, as only a pattern's can.
    after_dollar: bool,
    /// The last quoted text printed, and where in `out` it starts and ends.
    printed: (String, usize, usize),
}

impl WordPrinter {
    fn print(w: &Word, extra: Extra) -> String {
        let mut out = Self {
            extra,
            ..Self::default()
        };
        out.word(w);
        out.flush();
        out.out
    }

    fn word(&mut self, w: &Word) {
        if matches!(self.extra, Extra::Pattern)
            && let Word::Literal(s) = w
            && !s.is_empty()
        {
            // Only what would not read back the same is quoted: the rest
            // has to stay a pattern.
            for (i, c) in s.char_indices() {
                let end = i + c.len_utf8();
                if bare_in_pattern(c, &s[end..]) {
                    self.bare(&s[i..end]);
                } else {
                    self.quoted.get_or_insert_default().push(c);
                }
            }
            return;
        }
        if let Some(text) = single_quoted(w, self.at_start()) {
            self.quoted.get_or_insert_default().push_str(&text);
            return;
        }
        match w {
            // A `{` is quoted so that the text around it cannot make a
            // brace expansion that the word did not have.
            Word::Literal(s) => {
                for (i, piece) in s.split('{').enumerate() {
                    if i > 0 {
                        self.quoted.get_or_insert_default().push('{');
                    }
                    if !piece.is_empty() {
                        self.literal(piece);
                    }
                }
            }
            Word::Quoted(inner) => self.bare(&format!("\"{}\"", in_double_quotes(inner))),
            Word::Compound(parts) => {
                for part in parts {
                    self.word(part);
                }
            }
            other => self.bare(&expansion(other)),
        }
    }

    /// Whether nothing of the word is printed yet.
    const fn at_start(&self) -> bool {
        self.out.is_empty() && self.quoted.is_none()
    }

    /// Prints literal text bare, apart from what [`Extra`] quotes of it.
    fn literal(&mut self, piece: &str) {
        match self.extra {
            Extra::Nothing | Extra::Pattern => self.bare(piece),
            Extra::Name => {
                let Some(end) = piece.find(|c: char| !c.is_ascii_alphanumeric() && c != '_') else {
                    return self.quoted.get_or_insert_default().push_str(piece);
                };
                self.extra = Extra::Nothing;
                self.quoted.get_or_insert_default().push_str(&piece[..end]);
                self.bare(&piece[end..]);
            }
            Extra::Brackets => {
                let mut last = 0;
                for (i, bracket) in piece.match_indices(['[', ']', '}']) {
                    if i > last {
                        self.bare(&piece[last..i]);
                    }
                    self.quoted.get_or_insert_default().push_str(bracket);
                    last = i + bracket.len();
                }
                if last < piece.len() {
                    self.bare(&piece[last..]);
                }
            }
        }
    }

    fn bare(&mut self, text: &str) {
        self.flush();
        // A `$` in a pattern would make `$$` or `$"` with what follows.
        if self.after_dollar && text.starts_with(['$', '"']) {
            let quoted = self.take_dollar();
            self.push_quoted(quoted);
        }
        self.out.push_str(text);
        self.after_dollar = text.ends_with('$');
    }

    fn flush(&mut self) {
        let Some(mut text) = self.quoted.take() else {
            return;
        };
        // A `$` in a pattern would make `$'...'` of the quotes: a backslash
        // keeps them apart, but for a newline, which it would remove.
        if self.after_dollar {
            match text.chars().next() {
                None => return,
                Some('\n' | '\x01'..='\x03') => text.insert_str(0, &self.take_dollar()),
                Some(c) => {
                    self.after_dollar = false;
                    self.out.push('\\');
                    self.out.push(c);
                    text.remove(0);
                    if text.is_empty() {
                        return;
                    }
                }
            }
        }
        self.push_quoted(text);
    }

    /// Takes back the bare `$` just printed, to be quoted, along with the
    /// quoted text it follows: two pairs of quotes would read back as one.
    fn take_dollar(&mut self) -> String {
        self.out.pop();
        let (before, start, end) = std::mem::take(&mut self.printed);
        if end == self.out.len() && end > 0 {
            self.out.truncate(start);
            before + "$"
        } else {
            "$".to_owned()
        }
    }

    fn push_quoted(&mut self, text: String) {
        self.after_dollar = false;
        let start = self.out.len();
        self.out.push_str(&shell_quote_always(&text));
        self.printed = (text, start, self.out.len());
    }
}

/// The text of `w`, when it is printed in single quotes; `at_start` says
/// whether `w` begins the word.
fn single_quoted(w: &Word, at_start: bool) -> Option<String> {
    match w {
        // A `#` beginning the word is quoted so that it cannot start a
        // comment; anywhere else it is plain text.
        Word::Literal(s)
            if s.is_empty()
                || (at_start && s.starts_with('#'))
                || s.contains(|c: char| " \t\r\n;&|<>()'\"\\$`\x01\x02\x03".contains(c)) =>
        {
            Some(s.clone())
        }
        Word::Quoted(inner) if !expands(inner) => Some(literal_text(inner)),
        _ => None,
    }
}

/// `$name`, `$(cmd)` or `$((expr))` as source text.
fn expansion(w: &Word) -> String {
    match w {
        Word::Var(name) => format!("${{{name}}}"),
        Word::Arith(expr) => format!("$(({expr}))"),
        Word::CmdSub(cmd) => format!("$({})", substitution(cmd)),
        Word::ProcSub { cmd, output } => {
            format!("{}({})", if *output { '>' } else { '<' }, substitution(cmd))
        }
        Word::Assign(assign) => {
            let mut out = assign.name.clone();
            if let Some(index) = &assign.index {
                out.push_str(&subscript(index));
            }
            out.push_str(if assign.append { "+=" } else { "=" });
            match &assign.value {
                AssignValue::Scalar(value) => out.push_str(&word(value)),
                AssignValue::Array(items) => {
                    let items: Vec<String> = items
                        .iter()
                        .map(|item| {
                            item.index.as_ref().map_or_else(
                                || plain_item(&item.value),
                                |index| {
                                    format!(
                                        "{}{}{}",
                                        subscript(index),
                                        if item.append { "+=" } else { "=" },
                                        word(&item.value)
                                    )
                                },
                            )
                        })
                        .collect();
                    out.push('(');
                    out.push_str(&items.join(" "));
                    // A last item ending in `)` would read on through this
                    // one: `$((...) )` closed by `))` is arithmetic.
                    if items.last().is_some_and(|item| item.ends_with(')')) {
                        out.push(' ');
                    }
                    out.push(')');
                }
            }
            out
        }
        other => word(other),
    }
}

/// The inside of a `$(...)`, `<(...)` or `>(...)`: a subshell is set off
/// by a space, so that `$( (...))` does not read as arithmetic, and so is
/// a `)` it ends with.
fn substitution(cmd: &Command) -> String {
    // `$()` holds an empty subshell, which would print with a line break
    // that ends the line under a pending here-document or a `#`.
    if let Command::Group(group) = cmd
        && group.subshell
        && group.body.is_empty()
    {
        return String::new();
    }
    let mut p = Printer::default();
    p.command(cmd);
    let (mut body, heredoc_end) = p.finish_with_heredoc_end();
    if heredoc_end {
        body.push('\n');
    }
    if body.starts_with('(') {
        body.insert(0, ' ');
    }
    // Nor does a closing `)` read as the end of `))`, of a `$((...) )` the
    // body ends with.
    if body.ends_with(')') {
        body.push(' ');
    }
    body
}

fn expands(w: &Word) -> bool {
    match w {
        Word::Literal(_) => false,
        Word::Compound(parts) => parts.iter().any(expands),
        Word::Quoted(inner) => expands(inner),
        _ => true,
    }
}

fn literal_text(w: &Word) -> String {
    match w {
        Word::Literal(s) => s.clone(),
        Word::Compound(parts) => parts.iter().map(literal_text).collect(),
        Word::Quoted(inner) => literal_text(inner),
        _ => String::new(),
    }
}

/// The inside of a double-quoted word.
fn in_double_quotes(w: &Word) -> String {
    match w {
        Word::Literal(s) => {
            let mut out = String::with_capacity(s.len());
            for c in s.chars() {
                if matches!(c, '$' | '`' | '"' | '\\') {
                    out.push('\\');
                }
                out.push(c);
            }
            out
        }
        Word::Compound(parts) => parts.iter().map(in_double_quotes).collect(),
        Word::Quoted(inner) => in_double_quotes(inner),
        other => expansion(other),
    }
}

/// Whether `c`, before `rest` in pattern text, reads back the same unquoted
/// inside `[[ ]]`.
fn bare_in_pattern(c: char, rest: &str) -> bool {
    match c {
        '$' => {
            !rest.starts_with(|c: char| c.is_ascii_alphanumeric() || "_{(@*#?$!-'\"".contains(c))
        }
        c => !" \t\r\n;&'\"\\`\x01\x02\x03".contains(c),
    }
}

/// A `[[ ... ]]` expression as source text.
fn cond(expr: &CondExpr) -> String {
    match expr {
        CondExpr::Word(w) => cond_word(w),
        CondExpr::Unary(op, w) => format!("{op} {}", cond_word(w)),
        CondExpr::Binary(a, op, b) if matches!(op.as_str(), "==" | "=" | "!=" | "=~") => {
            format!(
                "{} {op} {}",
                cond_word(a),
                quote_cond_token(WordPrinter::print(b, Extra::Pattern))
            )
        }
        CondExpr::Binary(a, op, b) => format!("{} {op} {}", cond_word(a), cond_word(b)),
        CondExpr::Not(inner) => format!("! {}", cond_operand(inner)),
        CondExpr::And(a, b) => format!("{} && {}", cond_operand(a), cond_operand(b)),
        CondExpr::Or(a, b) => format!("{} || {}", cond_operand(a), cond_operand(b)),
    }
}

/// An operand of `!`, `&&` or `||`, parenthesized when it is itself one
/// of the last two.
fn cond_operand(expr: &CondExpr) -> String {
    match expr {
        CondExpr::And(..) | CondExpr::Or(..) => format!("( {} )", cond(expr)),
        _ => cond(expr),
    }
}

/// An operand in a `[[ ... ]]`.
fn cond_word(w: &Word) -> String {
    quote_cond_token(word(w))
}

/// `text`, quoted if by itself it would negate the expression or end it.
fn quote_cond_token(text: String) -> String {
    if matches!(text.as_str(), "!" | "]]") {
        shell_quote_always(&text)
    } else {
        text
    }
}
