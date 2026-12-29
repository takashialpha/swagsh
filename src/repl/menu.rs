//! The completions Tab shows when there are several, as fish shows them.
//!
//! Tab again or the arrows move through them, putting each in the line;
//! Enter takes the one chosen, Escape goes back to what was typed, and any
//! other key takes it and goes on editing. Enter with none chosen runs the
//! line. A list too long for the screen scrolls.

use std::fmt::Write as _;
use std::io::{self, Write};

use rustix::termios::{self, LocalModes, OptionalActions, SpecialCodeIndex};
use rustyline::completion::{Candidate, Pair};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// How the menu ended.
pub enum Outcome {
    /// Go on editing the line, with the cursor at the offset.
    Edit(String, usize),
    /// Run the line.
    Run(String),
    /// Ctrl-C: drop the line.
    Interrupted,
}

/// What the menu is for.
pub struct Request<'a> {
    /// The prompt as shown, which may span lines.
    pub prompt: &'a str,
    /// The line, with the cursor at `pos` after the word at `start`.
    pub line: &'a str,
    pub pos: usize,
    pub start: usize,
    pub candidates: &'a [Pair],
    /// The line as the editor colors it.
    pub highlight: &'a dyn Fn(&str) -> String,
}

/// Shows the menu below the line the editor has just given up, the
/// cursor at the start of the row below it, and returns with the cursor
/// where the prompt starts, the menu gone.
///
/// # Errors
///
/// Returns an error if the terminal cannot be read or written.
pub fn choose(request: &Request<'_>) -> io::Result<Outcome> {
    let _raw = RawMode::new()?;
    let mut menu = Menu::new(request);
    let outcome = loop {
        menu.draw(true)?;
        match read_key((menu.width, menu.height))? {
            Key::Resized => {}
            Key::Next => menu.step(1),
            Key::Previous => menu.step(-1),
            Key::Right => menu.column(1),
            Key::Left => menu.column(-1),
            Key::Enter if menu.selected.is_none() => {
                break Outcome::Run(menu.text().0);
            }
            Key::Enter | Key::Other => {
                let (line, pos) = menu.text();
                break Outcome::Edit(line, pos);
            }
            Key::Escape => {
                menu.selected = None;
                let (line, pos) = menu.text();
                break Outcome::Edit(line, pos);
            }
            Key::Backspace => {
                let (mut line, pos) = menu.text();
                let before = line[..pos].chars().next_back().map_or(0, char::len_utf8);
                line.replace_range(pos - before..pos, "");
                break Outcome::Edit(line, pos - before);
            }
            Key::Text(typed) => {
                let (mut line, pos) = menu.text();
                line.insert_str(pos, &typed);
                break Outcome::Edit(line, pos + typed.len());
            }
            Key::Interrupt => break Outcome::Interrupted,
        }
    };
    match &outcome {
        Outcome::Edit(..) => menu.clear()?,
        // The line stays on the screen above what runs, or the next prompt.
        Outcome::Run(_) | Outcome::Interrupted => {
            let rows = menu.draw(false)?;
            let down = rows.total - 1 - rows.cursor.0;
            if down > 0 {
                write!(menu.out, "\x1b[{down}B")?;
            }
            menu.out.write_all(b"\r\n")?;
            menu.out.flush()?;
        }
    }
    Ok(outcome)
}

/// Takes away `line` after `prompt`, which the editor has just drawn and
/// left with the cursor below, to draw them again in the same place.
///
/// # Errors
///
/// Returns an error if the terminal cannot be written.
pub fn erase(prompt: &str, line: &str) -> io::Result<()> {
    let shown = format!("{prompt}{line}");
    let up = Rows::of(&shown, shown.len(), screen().0).wrapped_end + 1;
    let mut out = io::stderr();
    write!(out, "\r\x1b[{up}A\x1b[J")?;
    out.flush()
}

struct Menu<'a> {
    request: &'a Request<'a>,
    /// The line with what every candidate starts with filled in, and the
    /// cursor after it.
    typed: (String, usize),
    selected: Option<usize>,
    /// The first row of the list shown, when it does not fit.
    top: usize,
    layout: Layout,
    /// The terminal's size.
    width: usize,
    height: usize,
    /// How many rows the cursor is below the first row of the prompt.
    up: usize,
    /// The line and cursor last drawn; `None` before the first time, with
    /// the cursor below the end of the line where the editor left it.
    drawn: Option<(String, usize)>,
    out: io::Stderr,
}

impl<'a> Menu<'a> {
    fn new(request: &'a Request<'a>) -> Self {
        let (width, height) = screen();
        let typed = super::helper::Request::completed(
            request.line,
            request.pos,
            request.start,
            request.candidates,
        );
        let mut menu = Self {
            request,
            typed,
            selected: None,
            top: 0,
            layout: Layout::new(request.candidates, width),
            width,
            height,
            up: 0,
            drawn: None,
            out: io::stderr(),
        };
        menu.up = menu.cursor_row();
        menu
    }

    /// The line and cursor as the menu stands.
    fn text(&self) -> (String, usize) {
        let Some(i) = self.selected else {
            return self.typed.clone();
        };
        let r = self.request;
        let replacement = &r.candidates[i].replacement;
        (
            format!("{}{replacement}{}", &r.line[..r.start], &r.line[r.pos..]),
            r.start + replacement.len(),
        )
    }

    /// Moves the choice `by` candidates on, round the ends.
    const fn step(&mut self, by: isize) {
        let n = self.request.candidates.len();
        self.selected = Some(match self.selected {
            None if by < 0 => n - 1,
            None => 0,
            Some(i) => (i + n).wrapping_add_signed(by) % n,
        });
    }

    /// Moves the choice to the next or the previous column, if there is a
    /// candidate there.
    const fn column(&mut self, by: isize) {
        let Some(i) = self.selected else {
            return self.step(by);
        };
        if let Some(j) = i.checked_add_signed(by * self.layout.rows.cast_signed())
            && j < self.request.candidates.len()
        {
            self.selected = Some(j);
        }
    }

    /// How many rows the cursor is below the first row of the prompt, at
    /// the terminal's width: one that wraps lines again when resized moves
    /// the cursor with the text.
    fn cursor_row(&self) -> usize {
        let prompt = self.request.prompt;
        if let Some((line, pos)) = &self.drawn {
            Rows::of(&format!("{prompt}{line}"), prompt.len() + pos, self.width)
                .cursor
                .0
        } else {
            let shown = format!("{prompt}{}", self.request.line);
            Rows::of(&shown, shown.len(), self.width).wrapped_end + 1
        }
    }

    /// Takes in a new size of the terminal.
    fn resize(&mut self) {
        let (width, height) = screen();
        if (width, height) == (self.width, self.height) {
            return;
        }
        (self.width, self.height) = (width, height);
        self.up = self.cursor_row();
        self.layout = Layout::new(self.request.candidates, width);
        self.top = 0;
    }

    /// Draws the prompt, the line and, `with_list`, the list below; says
    /// where the line went.
    fn draw(&mut self, with_list: bool) -> io::Result<Rows> {
        self.resize();
        let (line, pos) = self.text();
        let prompt = self.request.prompt;
        let shown = format!("{prompt}{line}");
        let rows = Rows::of(&shown, prompt.len() + pos, self.width);
        let mut frame = String::from("\x1b[?2026h");
        self.to_top(&mut frame);
        frame.push_str("\x1b[J");
        frame.push_str(&prompt.replace('\n', "\r\n"));
        frame.push_str(&(self.request.highlight)(&line).replace('\n', "\r\n"));
        let mut below = 0;
        if with_list {
            let room = self.height.saturating_sub(rows.total + 1).max(1);
            for row in self.visible(room) {
                frame.push_str("\r\n");
                frame.push_str(&row);
                below += 1;
            }
        }
        // Back from the last row drawn to the cursor.
        let last = rows.total - 1 + below;
        if last > rows.cursor.0 {
            let _ = write!(frame, "\x1b[{}A", last - rows.cursor.0);
        }
        frame.push('\r');
        if rows.cursor.1 > 0 {
            let _ = write!(frame, "\x1b[{}C", rows.cursor.1);
        }
        frame.push_str("\x1b[?2026l");
        self.up = rows.cursor.0;
        self.drawn = Some((line, pos));
        self.out.write_all(frame.as_bytes())?;
        self.out.flush()?;
        Ok(rows)
    }

    /// Takes the menu away, leaving the cursor where the prompt starts for
    /// the editor to draw it again.
    fn clear(&mut self) -> io::Result<()> {
        let mut frame = String::new();
        self.to_top(&mut frame);
        frame.push_str("\x1b[J");
        self.up = 0;
        self.out.write_all(frame.as_bytes())?;
        self.out.flush()
    }

    fn to_top(&self, frame: &mut String) {
        frame.push('\r');
        if self.up > 0 {
            let _ = write!(frame, "\x1b[{}A", self.up);
        }
    }

    /// The rows of the list to show in `room` rows: all of them, or the
    /// part with the choice in it and a last row saying which part.
    fn visible(&mut self, room: usize) -> Vec<String> {
        let layout = &self.layout;
        let candidates = self.request.candidates;
        let row_of = |i: usize| i % layout.rows;
        if layout.rows <= room {
            return (0..layout.rows)
                .map(|row| layout.row(candidates, row, self.selected))
                .collect();
        }
        let room = room.saturating_sub(1).max(1);
        if let Some(i) = self.selected {
            let row = row_of(i);
            if row < self.top {
                self.top = row;
            } else if row >= self.top + room {
                self.top = row + 1 - room;
            }
        }
        let end = (self.top + room).min(layout.rows);
        let mut rows: Vec<String> = (self.top..end)
            .map(|row| layout.row(candidates, row, self.selected))
            .collect();
        rows.push(format!(
            "\x1b[2mrows {} to {} of {}\x1b[0m",
            self.top + 1,
            end,
            layout.rows
        ));
        rows
    }
}

/// Where text lands on the screen, `width` columns wide.
pub struct Rows {
    /// How many rows it takes.
    pub total: usize,
    /// The row and column of the cursor.
    pub cursor: (usize, usize),
    /// The row the editor puts the cursor on at the end of the text: past a
    /// row filled to the last column, where a terminal leaves it on that row.
    pub wrapped_end: usize,
}

impl Rows {
    /// Where `text` lands, with the cursor at byte `cursor`. Color
    /// sequences take no room.
    #[must_use]
    pub fn of(text: &str, cursor: usize, width: usize) -> Self {
        let width = width.max(1);
        let (mut row, mut col) = (0, 0);
        let mut at_cursor = (0, 0);
        let mut chars = text.char_indices();
        while let Some((i, c)) = chars.next() {
            if i == cursor {
                at_cursor = (row, col);
            }
            match c {
                '\n' => (row, col) = (row + 1, 0),
                '\x1b' => match chars.next() {
                    Some((_, '[')) => {
                        for (_, c) in chars.by_ref() {
                            if ('@'..='~').contains(&c) {
                                break;
                            }
                        }
                    }
                    // A title or link, ended by BEL or ESC `\`.
                    Some((_, ']')) => {
                        for (_, c) in chars.by_ref() {
                            if c == '\x07' || c == '\\' {
                                break;
                            }
                        }
                    }
                    _ => {}
                },
                c => {
                    let w = c.width().unwrap_or(0);
                    if col + w > width {
                        (row, col) = (row + 1, 0);
                    }
                    col += w;
                }
            }
        }
        if cursor >= text.len() {
            at_cursor = (row, col);
        }
        // A cursor at the last column shows on that row.
        if at_cursor.1 == width && at_cursor.1 > 0 {
            at_cursor.1 = width - 1;
        }
        Self {
            total: row + 1,
            cursor: at_cursor,
            wrapped_end: if col == width { row + 1 } else { row },
        }
    }
}

/// How the list is laid out: in `columns` of `width`, filled top to bottom.
struct Layout {
    width: usize,
    columns: usize,
    rows: usize,
    /// The screen's width.
    screen: usize,
}

impl Layout {
    fn new(candidates: &[Pair], screen: usize) -> Self {
        let screen = screen.max(2);
        let widest = candidates
            .iter()
            .map(|c| printable(c.display()).width())
            .max()
            .unwrap_or(0);
        let width = (widest + 2).min(screen - 1);
        let columns = (screen / width).max(1);
        Self {
            width,
            columns,
            rows: candidates.len().div_ceil(columns),
            screen,
        }
    }

    /// Row `row` of the list, the `selected` candidate in reverse video
    /// and what each does dimmed.
    fn row(&self, candidates: &[Pair], row: usize, selected: Option<usize>) -> String {
        let mut out = String::new();
        for column in 0..self.columns {
            let i = column * self.rows + row;
            let Some(candidate) = candidates.get(i) else {
                break;
            };
            let room = if self.columns == 1 {
                self.screen - 1
            } else {
                self.width.saturating_sub(2).max(1)
            };
            let text = cut(&printable(candidate.display()), room);
            let pad = " ".repeat(self.width.min(self.screen - 1).saturating_sub(text.width()));
            let (name, what) = split_description(candidate, &text);
            if selected == Some(i) {
                let _ = write!(out, "\x1b[7m{text}{pad}\x1b[0m");
            } else if what.is_empty() {
                let _ = write!(out, "{name}{pad}");
            } else {
                let _ = write!(out, "{name}\x1b[2m{what}\x1b[0m{pad}");
            }
        }
        out
    }
}

/// `text` safe to print: a file name can hold a newline or an escape
/// sequence, shown as `^J` and `^[` as bash does, and bytes that are not
/// UTF-8, shown as `\xff`.
#[must_use]
pub fn printable(text: &str) -> std::borrow::Cow<'_, str> {
    let plain = |c: char| !c.is_control() && crate::bytes::raw_byte(c).is_none();
    if text.chars().all(plain) {
        return text.into();
    }
    let mut out = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        if let Some(byte) = crate::bytes::raw_byte(c) {
            let _ = write!(out, "\\x{byte:02x}");
        } else if c.is_ascii_control() {
            out.push('^');
            out.push(char::from(u8::try_from(c).unwrap_or(b'?') ^ 0x40));
        } else if c.is_control() {
            let _ = write!(out, "\\u{:04x}", u32::from(c));
        } else {
            out.push(c);
        }
    }
    out.into()
}

/// `text` cut to `room` columns, ending in an ellipsis if cut.
#[must_use]
pub fn cut(text: &str, room: usize) -> String {
    if text.width() <= room {
        return text.to_owned();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in text.chars() {
        let w = c.width().unwrap_or(0);
        if used + w + 1 > room {
            break;
        }
        out.push(c);
        used += w;
    }
    out.push('…');
    out
}

/// `text`, how `candidate` is shown, as its name and what it does: an
/// option or subcommand is shown with that after two spaces.
fn split_description<'t>(candidate: &Pair, text: &'t str) -> (&'t str, &'t str) {
    let name = candidate.replacement.trim_end();
    if text.len() > name.len()
        && text.starts_with(name)
        && let Some(at) = text.find("  ")
    {
        return text.split_at(at);
    }
    (text, "")
}

/// The terminal's width and height.
fn screen() -> (usize, usize) {
    termios::tcgetwinsize(io::stderr()).map_or((80, 24), |size| {
        let or = |n: u16, default| if n == 0 { default } else { usize::from(n) };
        (or(size.ws_col, 80), or(size.ws_row, 24))
    })
}

enum Key {
    /// The terminal is no longer `size`.
    Resized,
    Next,
    Previous,
    Left,
    Right,
    Enter,
    Escape,
    Backspace,
    Interrupt,
    Text(String),
    Other,
}

/// The next key pressed, in [`RawMode`], or [`Key::Resized`] once the
/// terminal is no longer `size`. The end of input counts as Ctrl-C.
fn read_key(size: (usize, usize)) -> io::Result<Key> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let wait = Timespec {
        tv_sec: 0,
        tv_nsec: 100_000_000,
    };
    let stdin = io::stdin();
    loop {
        let mut fds = [PollFd::new(&stdin, PollFlags::IN)];
        match poll(&mut fds, Some(&wait)) {
            Ok(0) | Err(rustix::io::Errno::INTR) => {}
            Ok(_) => break,
            Err(e) => return Err(e.into()),
        }
        if screen() != size {
            return Ok(Key::Resized);
        }
    }
    let mut buf = vec![0u8; 64];
    let mut n = read_some(&mut buf)?;
    if n == 0 {
        return Ok(Key::Interrupt);
    }
    // Typed text can arrive cut inside a character: read the rest of it.
    while buf[0] >= b' ' && std::str::from_utf8(&buf[..n]).is_err_and(|e| e.error_len().is_none()) {
        if n == buf.len() {
            buf.push(0);
        }
        match read_some(&mut buf[n..=n])? {
            0 => break,
            more => n += more,
        }
    }
    Ok(match &buf[..n] {
        b"\t" | b"\x0e" | b"\x1b[B" | b"\x1bOB" => Key::Next,
        b"\x1b[Z" | b"\x10" | b"\x1b[A" | b"\x1bOA" => Key::Previous,
        b"\x1b[C" | b"\x1bOC" => Key::Right,
        b"\x1b[D" | b"\x1bOD" => Key::Left,
        b"\r" | b"\n" => Key::Enter,
        b"\x1b" => Key::Escape,
        b"\x7f" | b"\x08" => Key::Backspace,
        b"\x03" => Key::Interrupt,
        // Bytes that are not UTF-8 are kept, as the shell keeps them.
        typed if typed[0] >= b' ' && typed[0] != 0x7f => {
            Key::Text(crate::bytes::decode(typed).into_owned())
        }
        _ => Key::Other,
    })
}

/// Reads what there is from the terminal into `buf`, at least a byte;
/// 0 at the end of input.
fn read_some(buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match rustix::io::read(io::stdin(), &mut *buf) {
            Ok(n) => return Ok(n),
            Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

/// The terminal, sending each key as it is pressed while this lives.
struct RawMode {
    saved: termios::Termios,
}

impl RawMode {
    fn new() -> io::Result<Self> {
        let saved = termios::tcgetattr(io::stdin())?;
        let mut raw = saved.clone();
        raw.local_modes -= LocalModes::ICANON | LocalModes::ECHO | LocalModes::ISIG;
        raw.special_codes[SpecialCodeIndex::VMIN] = 1;
        raw.special_codes[SpecialCodeIndex::VTIME] = 0;
        termios::tcsetattr(io::stdin(), OptionalActions::Now, &raw)?;
        Ok(Self { saved })
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = termios::tcsetattr(io::stdin(), OptionalActions::Now, &self.saved);
    }
}
