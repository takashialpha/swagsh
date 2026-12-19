#![no_main]

use std::sync::OnceLock;

use libfuzzer_sys::fuzz_target;
use rustyline::completion::Completer as _;
use rustyline::highlight::Highlighter as _;
use rustyline::hint::Hinter as _;
use swagsh::repl::helper::ShellHelper;
use swagsh::repl::{manpage, menu, usage};

// What the line editor runs on every key (highlighting, the suggestion)
// and on Tab, over any line and cursor, and the readers of man pages and
// `--help` over any text. A release build aborts on a panic, which here
// would end the user's interactive shell. Completion leaves man pages and
// `--help` off, so no program is run.
fuzz_target!(|input: (String, String, u8, u8)| {
    let (line, page, at, width) = input;
    let cuts: Vec<usize> = line
        .char_indices()
        .map(|(i, _)| i)
        .chain([line.len()])
        .collect();
    let pos = cuts[usize::from(at) % cuts.len()];

    let helper = helper();
    let history = rustyline::history::DefaultHistory::new();
    let ctx = rustyline::Context::new(&history);
    let _ = helper.complete(&line, pos, &ctx);
    let _ = helper.hint(&line, pos, &ctx);
    let _ = helper.highlight(&line, pos);

    let _ = manpage::parse(&page);
    let _ = manpage::takes_operands(&manpage::synopsis(&page), "tool");
    let _ = manpage::option_words(&page);
    let _ = usage::parse(&page, "tool");

    let width = usize::from(width);
    let _ = menu::Rows::of(&line, pos, width);
    let _ = menu::cut(&line, width);
});

fn helper() -> &'static ShellHelper {
    static HELPER: OnceLock<ShellHelper> = OnceLock::new();
    HELPER.get_or_init(|| {
        let mut config = swagsh::repl::config::Config::default();
        config.completion.man = false;
        config.completion.help = false;
        let helper = ShellHelper::new(&config);
        let shell = swagsh::eval::Shell::new(swagsh::env::Env::from_process(), false);
        helper.refresh(&shell);
        helper
    })
}
