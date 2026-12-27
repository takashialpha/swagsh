//! Error messages as shells print them: `strerror(3)` text, without the
//! ` (os error N)` Rust's `Display` adds.

/// The bare `strerror(3)` message of an OS error; other errors pass through
/// unchanged.
pub fn strerror(err: impl std::fmt::Display) -> String {
    let msg = err.to_string();
    match msg.find(" (os error ") {
        Some(idx) => msg[..idx].to_owned(),
        None => msg,
    }
}

/// Writes `text` to standard error, with each byte that is not UTF-8 as
/// it was.
pub fn eprint_bytes(text: &str) {
    let _ = std::io::Write::write_all(&mut std::io::stderr(), &crate::bytes::encode(text));
}

/// Echoes source that was read, for `set -v`: whole lines, even when the
/// source ends without a newline.
pub fn echo_source(text: &str) {
    eprint_bytes(text);
    if !text.is_empty() && !text.ends_with('\n') {
        eprint_bytes("\n");
    }
}

/// Prints `swagsh: <message>`, through [`strerror`]: every error the
/// interpreter catches is reported here.
pub fn emit(err: impl std::fmt::Display) {
    let name = crate::paint::paint("swagsh:", crate::paint::ERROR, crate::paint::stderr());
    let text = format!("{name} {}\n", strerror(err));
    let _ = std::io::Write::write_all(&mut std::io::stderr(), &crate::bytes::encode(&text));
}
