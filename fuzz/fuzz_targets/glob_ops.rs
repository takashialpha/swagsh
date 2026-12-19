#![no_main]

use libfuzzer_sys::fuzz_target;
use swagsh::expand::{Anchor, glob_match, replace_matches, strip_prefix, strip_suffix};

// The `#`, `%` and `/` operators find their matches in one pass; this
// checks them against the obvious definition, `glob_match` tried on every
// candidate substring. Inputs are kept short so the reference stays cheap.
fuzz_target!(|input: (String, String)| {
    let (val, pat) = input;
    if val.chars().count() > 40 || pat.chars().count() > 16 {
        return;
    }
    let cuts: Vec<usize> = val
        .char_indices()
        .map(|(i, _)| i)
        .chain([val.len()])
        .collect();
    let matches = |a: usize, b: usize| glob_match(&pat, &val[a..b]);

    let prefix = |longest: bool| {
        let mut ends = cuts.iter().copied().filter(|&e| matches(0, e));
        let end = if longest {
            ends.next_back()
        } else {
            ends.next()
        };
        val[end.unwrap_or(0)..].to_owned()
    };
    let suffix = |longest: bool| {
        let mut starts = cuts.iter().copied().filter(|&s| matches(s, val.len()));
        let start = if longest {
            starts.next()
        } else {
            starts.next_back()
        };
        val[..start.unwrap_or(val.len())].to_owned()
    };
    for longest in [false, true] {
        assert_eq!(
            strip_prefix(&val, &pat, longest),
            prefix(longest),
            "prefix {longest}"
        );
        assert_eq!(
            strip_suffix(&val, &pat, longest),
            suffix(longest),
            "suffix {longest}"
        );
    }

    // An extended pattern never matches an empty value (tested in src/tests.rs).
    if val.is_empty() && pat.contains('(') {
        return;
    }
    // A pattern that can match empty text matches before each character
    // (or once in an empty value), as in bash, but not at the end.
    let replace = |all: bool| {
        if pat.is_empty() {
            return val.clone();
        }
        let mut out = String::new();
        let mut copied = 0;
        let starts = if val.is_empty() {
            &cuts[..]
        } else {
            &cuts[..cuts.len() - 1]
        };
        for &start in starts {
            if start < copied {
                continue;
            }
            let found = cuts
                .iter()
                .rev()
                .copied()
                .find(|&e| e >= start && matches(start, e));
            if let Some(end) = found {
                out.push_str(&val[copied..start]);
                out.push('<');
                out.push_str(&val[start..end]);
                out.push('>');
                copied = end;
                if !all {
                    break;
                }
            }
        }
        out.push_str(&val[copied..]);
        out
    };
    let mark = |m: &str| format!("<{m}>");
    assert_eq!(
        replace_matches(&val, &pat, Anchor::First, mark),
        replace(false),
        "first"
    );
    assert_eq!(
        replace_matches(&val, &pat, Anchor::All, mark),
        replace(true),
        "all"
    );
});
