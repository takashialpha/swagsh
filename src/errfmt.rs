//! Error messages as shells print them: `strerror(3)` text, without the
//! ` (os error N)` Rust's `Display` adds.

/// The bare `strerror(3)` message of an OS error; other errors pass through
/// unchanged.
///
/// ```
/// use swagsh::errfmt::strerror;
///
/// let e = std::io::Error::from_raw_os_error(2);
/// assert_eq!(strerror(e), "No such file or directory");
/// ```
pub fn strerror(err: impl std::fmt::Display) -> String {
    let msg = err.to_string();
    match msg.find(" (os error ") {
        Some(idx) => msg[..idx].to_owned(),
        None => msg,
    }
}

/// Prints `swagsh: <message>`, through [`strerror`]: every error the
/// interpreter catches is reported here.
pub fn emit(err: impl std::fmt::Display) {
    let name = crate::paint::paint("swagsh:", crate::paint::ERROR, crate::paint::stderr());
    eprintln!("{name} {}", strerror(err));
}
