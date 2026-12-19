//! Bytes that are not UTF-8, carried through the shell's text unchanged.
//!
//! The shell keeps words and values as `String`s, but a file name, an
//! argument or a program's output may hold any bytes. Each byte that is no
//! part of a UTF-8 character becomes one character of a range no text
//! uses, U+10FF80 to U+10FFFF (the last of Plane 16's private use area),
//! where it comes in, and the byte again where it goes out: to a file, a
//! program, its arguments, environment or a path. So `$(printf '\xff')`
//! is one character, as in bash, and writing it writes `0xff`.
//!
//! A real U+10FF80 to U+10FFFF read as UTF-8 would go out as a single byte;
//! no text is known to use them.

use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

/// The character byte `0x80 + n` becomes; [`raw_byte`] reads it back.
const BASE: u32 = 0x10_FF00;

/// The character standing for `byte`, one that is not UTF-8 on its own.
fn raw_char(byte: u8) -> char {
    char::from_u32(BASE + u32::from(byte)).unwrap_or(char::REPLACEMENT_CHARACTER)
}

/// The byte `c` stands for, if it is one of [`raw_char`]'s.
#[must_use]
pub fn raw_byte(c: char) -> Option<u8> {
    u32::from(c)
        .checked_sub(BASE)
        .and_then(|b| u8::try_from(b).ok())
        .filter(|&b| b >= 0x80)
}

/// `bytes` as text: UTF-8 as itself, any other byte as its stand-in.
#[must_use]
pub fn decode(bytes: &[u8]) -> Cow<'_, str> {
    if let Ok(text) = std::str::from_utf8(bytes) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(bytes.len() + 8);
    for chunk in bytes.utf8_chunks() {
        out.push_str(chunk.valid());
        out.extend(chunk.invalid().iter().map(|&b| raw_char(b)));
    }
    Cow::Owned(out)
}

/// [`decode`], for bytes already owned.
#[must_use]
pub fn decode_owned(bytes: Vec<u8>) -> String {
    match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(e) => decode(e.as_bytes()).into_owned(),
    }
}

/// Whether `text` holds a stand-in for a byte: every one starts `0xf4`, as
/// only characters from U+100000 up do.
fn has_raw(text: &str) -> bool {
    text.as_bytes().contains(&0xf4) && text.chars().any(|c| raw_byte(c).is_some())
}

/// `text` as the bytes it stands for.
#[must_use]
pub fn encode(text: &str) -> Cow<'_, [u8]> {
    if !has_raw(text) {
        return Cow::Borrowed(text.as_bytes());
    }
    let mut out = Vec::with_capacity(text.len());
    for c in text.chars() {
        match raw_byte(c) {
            Some(b) => out.push(b),
            None => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }
    Cow::Owned(out)
}

/// `text` with stand-ins that together make UTF-8 made that character:
/// `$'\xc3'$'\xa9'` is `é`, one character, as in bash.
#[must_use]
pub fn normalize(text: String) -> String {
    if !has_raw(&text) {
        return text;
    }
    match encode(&text) {
        Cow::Owned(bytes) => decode_owned(bytes),
        Cow::Borrowed(_) => text,
    }
}

/// A name or path from the system as text.
#[must_use]
pub fn from_os(s: &OsStr) -> Cow<'_, str> {
    decode(s.as_bytes())
}

/// [`from_os`], owned.
#[must_use]
pub fn from_os_owned(s: OsString) -> String {
    decode_owned(s.into_vec())
}

/// `text` as the system's string, for an argument, a variable or a path.
#[must_use]
pub fn to_os(text: &str) -> Cow<'_, OsStr> {
    match encode(text) {
        Cow::Borrowed(bytes) => Cow::Borrowed(OsStr::from_bytes(bytes)),
        Cow::Owned(bytes) => Cow::Owned(OsString::from_vec(bytes)),
    }
}

/// `text` as a path.
#[must_use]
pub fn path(text: &str) -> Cow<'_, Path> {
    match to_os(text) {
        Cow::Borrowed(s) => Cow::Borrowed(Path::new(s)),
        Cow::Owned(s) => Cow::Owned(PathBuf::from(s)),
    }
}
