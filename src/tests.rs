//! The shell's tests, in one place. Scripts run in-process through
//! [`crate::eval::Shell::run_source`] and are checked through the variables they set,
//! so nothing here depends on the shell's own output; the rest call the
//! function under test directly.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::env::Env;
use crate::eval::Shell;

/// A fresh, empty directory, removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("swagsh-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            std::fs::create_dir_all(&dir).is_ok(),
            "cannot create {}",
            dir.display()
        );
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Held while shell code runs, or a test starts processes. The shell forks
/// for subshells and `$(...)`, and a fork while another test thread holds a
/// lock (stderr's, say) would leave that lock held forever in the child;
/// and it reaps any child that exited, another test's included.
static SHELL: Mutex<()> = Mutex::new(());

fn one_at_a_time() -> MutexGuard<'static, ()> {
    SHELL.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs `src` in a new non-interactive shell; the shell and what it
/// returned.
fn run_status(src: &str) -> (Shell, anyhow::Result<crate::jobs::ExitStatus>) {
    let _lock = one_at_a_time();
    let mut shell = Shell::new(Env::from_process(), false);
    let status = shell.run_source(src, "test");
    (shell, status)
}

/// A non-interactive shell that has run `src`.
fn run(src: &str) -> Shell {
    run_status(src).0
}

/// The value of `name` after running `src`, empty if unset.
fn var(src: &str, name: &str) -> String {
    run(src).env.get(name).unwrap_or_default()
}

fn has_program(name: &str) -> bool {
    Command::new(name).arg("--version").output().is_ok()
}

mod parsing {
    use super::*;

    #[test]
    fn heredoc_body_before_cond_is_not_run() {
        let sh = run("read -r v <<EOF; [[ -n a ]] && w=t\nbody\nEOF\nafter=$?\n");
        assert_eq!(sh.env.get("v").as_deref(), Some("body"));
        assert_eq!(sh.env.get("w").as_deref(), Some("t"));
        assert_eq!(sh.env.get("after").as_deref(), Some("0"));
    }

    #[test]
    fn cond_from_alias_alone() {
        assert_eq!(var("alias t='[[ -n x ]]'\nt && r=yes\n", "r"), "yes");
    }

    #[test]
    fn cond_from_alias() {
        let src = "alias t='[[ -n x ]]' u='[[ a == a ]] && r=inner'\nt && r1=yes\nu\n";
        let sh = run(src);
        assert_eq!(sh.env.get("r1").as_deref(), Some("yes"));
        assert_eq!(sh.env.get("r").as_deref(), Some("inner"));
    }

    #[test]
    fn for_without_in_keeps_arguments_whole() {
        let src = "set -- 'a b' '*' ''; out=; for x do out+=\"[$x]\"; done; for x; do out+=\"<$x>\"; done";
        assert_eq!(var(src, "out"), "[a b][*][]<a b><*><>");
    }

    #[test]
    fn quotes_inside_quoted_backticks() {
        assert_eq!(var(r#"x="`echo "a b"`""#, "x"), "a b");
        assert_eq!(var(r#"x="pre `echo \"q\"` post""#, "x"), "pre q post");
        assert_eq!(var(r#"x="${u:-`echo "d v"`}""#, "x"), "d v");
        assert_eq!(var(r#"x="`echo \`echo nest\``""#, "x"), "nest");
    }
}

mod unparse {
    use crate::ast::{Command, Program};

    /// The definition of `f` printed back, if `src` parses to it.
    fn unparse(src: &str) -> Option<String> {
        let Program { body } = crate::parser::parse(src).ok()?;
        let [list] = body.as_slice() else { return None };
        let [item] = list.items.as_slice() else {
            return None;
        };
        let [Command::FunctionDef(def)] = item.command.commands.as_slice() else {
            return None;
        };
        Some(crate::unparse::function(&def.name, &def.body))
    }

    /// Prints `f` with `body`, and checks the printed text prints the same
    /// once parsed again.
    fn round_trip(body: &str) -> Option<String> {
        let first = unparse(&format!("f() {{\n{body}\n}}\n"))?;
        assert_eq!(unparse(&first).as_deref(), Some(first.as_str()));
        Some(first)
    }

    // A word starting with `#` (brace expansion can make one) is quoted,
    // or it reads back as a comment.
    #[test]
    fn leading_hash_is_quoted() {
        assert_eq!(
            round_trip("echo {,#}x").as_deref(),
            Some("f () \n{ \n    echo x '#x'\n}")
        );
    }

    // `{#` prints as `'{'#`, which reads back as the same two parts.
    #[test]
    fn hash_after_brace_stays_bare() {
        assert_eq!(
            round_trip("echo {#").as_deref(),
            Some("f () \n{ \n    echo '{'#\n}")
        );
    }

    // A word `h[` is quoted, or it takes the next word into an assignment
    // subscript.
    #[test]
    fn open_subscript_name_is_quoted() {
        assert_eq!(
            round_trip("echo {h[,x]=1}").as_deref(),
            Some("f () \n{ \n    echo 'h'[ x]=1\n}")
        );
    }

    // A subscript holding a marker byte keeps its `]` unquoted, so the word
    // stays an assignment.
    #[test]
    fn subscript_brackets_are_quoted_when_unbalanced() {
        assert_eq!(
            round_trip("P[[\x01$]]=").as_deref(),
            Some("f () \n{ \n    P['[\x01$]']=''\n}")
        );
    }

    // A word `f=` before the command name is quoted, or it reads back as an
    // assignment.
    #[test]
    fn assignment_shaped_word_is_quoted() {
        assert_eq!(
            round_trip("{f=,i}").as_deref(),
            Some("f () \n{ \n    'f'= i\n}")
        );
        assert_eq!(
            round_trip("export {a=,b}").as_deref(),
            Some("f () \n{ \n    export 'a'= b\n}")
        );
    }

    // `s[=Q{]=` is a plain word, and stays one once its `{` is quoted.
    #[test]
    fn subscript_shaped_word_is_quoted() {
        assert_eq!(
            round_trip("s[=Q{]=").as_deref(),
            Some("f () \n{ \n    's'[=Q'{']=\n}")
        );
    }

    #[test]
    fn assignment_shaped_argument_stays_bare() {
        assert_eq!(
            round_trip("make CC=gcc").as_deref(),
            Some("f () \n{ \n    make CC=gcc\n}")
        );
    }

    // A `]` inside `$(...)` in a subscript does not end it, for the lexer's
    // look-ahead and its subscript reading alike.
    #[test]
    fn bracket_in_subscript_substitution() {
        assert_eq!(
            round_trip("a[[$(echo ])]= x").as_deref(),
            Some("f () \n{ \n    'a'[[$(echo ])]= x\n}")
        );
    }

    // A process substitution after a redirect operator is set apart from it,
    // or the two read as another operator.
    #[test]
    fn process_substitution_redirect_target() {
        assert_eq!(
            round_trip("cat < <(ls)").as_deref(),
            Some("f () \n{ \n    cat < <(ls)\n}")
        );
        assert_eq!(
            round_trip("cat < >(ls)").as_deref(),
            Some("f () \n{ \n    cat < >(ls)\n}")
        );
    }

    // `$()` prints on one line: a line break in it would end a
    // here-document line or a comment.
    #[test]
    fn empty_substitution() {
        assert_eq!(
            round_trip("echo $()# >()#").as_deref(),
            Some("f () \n{ \n    echo $()# >()#\n}")
        );
        assert_eq!(
            round_trip("$(<<n|<())").as_deref(),
            Some("f () \n{ \n    $( <<EOF | <()\nEOF\n)\n}")
        );
    }

    // Inside `$(...)`, a `#` right after a process substitution goes on the
    // word, as it does outside, and starts no comment.
    #[test]
    fn hash_after_process_substitution_in_substitution() {
        assert_eq!(
            round_trip("`>()#`").as_deref(),
            Some("f () \n{ \n    $(>()#)\n}")
        );
    }

    // Inside `$(...)`, a process substitution's here-document is read apart
    // from the one before it.
    #[test]
    fn heredoc_in_process_substitution_in_substitution() {
        assert_eq!(
            round_trip("$(<<n|<(n<<m))").as_deref(),
            Some("f () \n{ \n    $( <<EOF | <(n <<EOF\nEOF\n)\nEOF\n)\n}")
        );
    }

    // `{` and `}` in a subscript are quoted alike, so its end is still found.
    #[test]
    fn braces_in_subscript() {
        assert_eq!(
            round_trip("t[[{}]]=").as_deref(),
            Some("f () \n{ \n    t['[{}]']=''\n}")
        );
    }

    // A marker byte inside `$(...)` in a subscript is no quote, so the word
    // stays an assignment.
    #[test]
    fn marker_byte_in_subscript_substitution() {
        assert_eq!(
            round_trip("t[$(echo \x01)]=1").as_deref(),
            Some("f () \n{ \n    t[$(echo '\x01')]=1\n}")
        );
    }

    // Inside `$(...)`, the `case` of the word `case'{'in` is no reserved
    // word.
    #[test]
    fn quoted_keyword_in_substitution() {
        assert_eq!(
            round_trip("`case{in`").as_deref(),
            Some("f () \n{ \n    $(case'{'in)\n}")
        );
    }

    // In `"$$(...)"`, `$$` is the parameter, for lexer and parser alike.
    #[test]
    fn pid_before_paren_in_double_quotes() {
        assert_eq!(
            round_trip("echo \"$$(x)\"").as_deref(),
            Some("f () \n{ \n    echo \"${$}(x)\"\n}")
        );
    }

    // An array item `[{]=` is a plain value, and stays one once its `{` is
    // quoted.
    #[test]
    fn index_shaped_array_item() {
        assert_eq!(
            round_trip("B=([{]=)").as_deref(),
            Some("f () \n{ \n    B=('[{]'=)\n}")
        );
        assert_eq!(
            round_trip("B=([[{}]=)").as_deref(),
            Some("f () \n{ \n    B=('[[{}]'=)\n}")
        );
        assert_eq!(
            round_trip("B=([k]=v x)").as_deref(),
            Some("f () \n{ \n    B=([k]=v x)\n}")
        );
    }

    // The subscript `[[}]` ends at its `]`, for the lexer as for the parser.
    #[test]
    fn subscript_the_lexer_reads_on_past() {
        assert_eq!(
            round_trip("t[[}]=<]=<]=").as_deref(),
            Some("f () \n{ \n    t['[}']='<]=' <]=\n}")
        );
    }

    // A `(` inside double quotes in a subscript is not counted.
    #[test]
    fn paren_in_double_quoted_subscript() {
        assert_eq!(
            round_trip("d[\"($i\"]=1").as_deref(),
            Some("f () \n{ \n    d[\"(${i}\"]=1\n}")
        );
    }

    // `{,$}` puts a `$` before `${...}`, leaving its text plain: a marker byte
    // in it stays text, not a process substitution.
    #[test]
    fn marker_byte_in_expansion_left_plain_by_braces() {
        assert_eq!(
            round_trip("{,$}${\x03A()}").as_deref(),
            Some("f () \n{ \n    ${\x03A()} ${$}'{\x03A()}'\n}")
        );
    }

    #[test]
    fn closed_subscript_stays_bare() {
        assert_eq!(
            round_trip("echo a[b] h[x]=1").as_deref(),
            Some("f () \n{ \n    echo a[b] h[x]=1\n}")
        );
    }

    #[test]
    fn inner_hash_stays_bare() {
        assert_eq!(
            round_trip("echo a#b").as_deref(),
            Some("f () \n{ \n    echo a#b\n}")
        );
    }
}

mod arrays {
    use super::*;

    #[test]
    fn append_keeps_indices() {
        let sh =
            run("a=(x); a+=(y z); a[10]=w; a+=(v); all=\"${a[*]}\"; keys=\"${!a[*]}\"; n=${#a[@]}");
        assert_eq!(sh.env.get("all").as_deref(), Some("x y z w v"));
        assert_eq!(sh.env.get("keys").as_deref(), Some("0 1 2 10 11"));
        assert_eq!(sh.env.get("n").as_deref(), Some("5"));
    }

    #[test]
    fn append_to_a_scalar_or_an_associative_array() {
        assert_eq!(var("s=one; s+=(two); x=\"${s[*]}\"", "x"), "one two");
        assert_eq!(
            var("declare -A m=([k]=1 [j]=2); m+=([l]=3); n=${#m[@]}", "n"),
            "3"
        );
    }

    #[test]
    fn mapfile_and_read_delimiters() {
        let sh = run(
            "mapfile -t -d , b <<< '1,2,3'; x=\"${b[0]}|${b[1]}|${b[2]}\"; read -r -d : p q <<< 'x y:z'",
        );
        assert_eq!(sh.env.get("x").as_deref(), Some("1|2|3\n"));
        assert_eq!(sh.env.get("p").as_deref(), Some("x"));
        assert_eq!(sh.env.get("q").as_deref(), Some("y"));
    }
}

mod namerefs {
    use super::*;

    #[test]
    fn reference_to_itself_is_plain() {
        assert_eq!(var("f() { local -n r=$1; r=7; out=$r; }; f r", "out"), "7");
    }

    #[test]
    fn cycle_through_two_names() {
        let sh = run("declare -n a=b; declare -n b=a; a=1; x=$a");
        assert_eq!(sh.env.get("x").as_deref(), Some("1"));
        assert_eq!(sh.env.get("b").as_deref(), Some("1"));
    }

    #[test]
    fn ordinary_references_still_work() {
        assert_eq!(var("declare -n c=d; d=5; c=6; x=$d$c", "x"), "66");
    }
}

mod patterns {
    use super::*;

    /// Nested groups that can split a run many ways: without memoizing,
    /// matching takes time exponential in its length (bash hangs here).
    #[test]
    fn nested_extglob_groups_stay_fast() {
        let src =
            "shopt -s extglob; x=$(printf 'a%.0s' {1..40}); [[ ${x}b == +(+(a)|+(a|aa))c ]]; s=$?";
        assert_eq!(var(src, "s"), "1");
    }
}

mod environment {
    use super::one_at_a_time;
    use crate::sys::set_process_var;

    #[test]
    fn unstorable_names_and_values_do_not_panic() {
        // Under the lock: other tests read the environment meanwhile.
        let _lock = one_at_a_time();
        set_process_var("SWAGSH_TEST=X", "v");
        set_process_var("", "v");
        set_process_var("SWAGSH_TEST_NUL", "a\0b");
        assert_eq!(std::env::var("SWAGSH_TEST_NUL").ok().as_deref(), Some("a"));
        crate::sys::remove_process_var("SWAGSH_TEST_NUL");
    }

    #[test]
    fn ansi_c_string_ends_at_nul() {
        use crate::expand::ansi_c_unescape;
        assert_eq!(ansi_c_unescape("a\\0b"), "a");
        assert_eq!(ansi_c_unescape("c\\x00d"), "c");
        assert_eq!(ansi_c_unescape("e\\c@f"), "e");
        assert_eq!(ansi_c_unescape("g\\th"), "g\th");
    }
}

mod errors {
    use crate::errfmt::strerror;

    #[test]
    fn os_errors_lose_rusts_suffix() {
        let e = std::io::Error::from_raw_os_error(2);
        assert_eq!(strerror(e), "No such file or directory");
        assert_eq!(strerror("plain (not os)"), "plain (not os)");
    }
}

mod printf {
    use super::*;

    #[test]
    fn huge_width_or_precision_fails() {
        for format in ["%99999999999999999999d", "%.99999999999999999999s", "%*d"] {
            let sh = run(&format!(
                "printf -v x '{format}' 9223372036854775807 1 2; s=$?"
            ));
            assert_eq!(sh.env.get("s").as_deref(), Some("1"), "{format}");
            assert_eq!(sh.env.get("x").as_deref(), Some(""), "{format}");
        }
    }

    #[test]
    fn ordinary_widths() {
        assert_eq!(
            var("printf -v x '%5s|%-4d|%.2s|' a 7 xyz", "x"),
            "    a|7   |xy|"
        );
    }
}

mod set_options {
    use super::*;

    #[test]
    fn o_inside_a_group() {
        let sh = run("set -euo pipefail");
        assert!(sh.errexit && sh.nounset && sh.pipefail);
        let sh = run("set -eo pipefail -u");
        assert!(sh.errexit && sh.nounset && sh.pipefail);
    }

    #[test]
    fn bash_options_scripts_set() {
        let sh = run("set -E -T -B -h -o posix -o errtrace -o functrace; f=$-");
        assert!(sh.errtrace && sh.functrace && sh.posix);
        assert_eq!(sh.env.get("f").as_deref(), Some("BEhT"));
        assert_eq!(var("(set +B); s=$?", "s"), "2");
    }

    #[test]
    fn functions_inherit_traps_only_when_asked() {
        let calls = |src: &str| var(&format!("out=; {src}"), "out");
        assert_eq!(
            calls("trap 'out+=R' RETURN; f() { :; }; f; trap - RETURN"),
            ""
        );
        assert_eq!(
            calls("set -T; trap 'out+=R' RETURN; f() { :; }; f; trap - RETURN"),
            "R"
        );
        assert_eq!(
            calls("trap 'out+=E' ERR; f() { false; out+=in; }; f; trap - ERR"),
            "in"
        );
        assert_eq!(
            calls("set -E; trap 'out+=E' ERR; f() { false; out+=in; }; f; trap - ERR"),
            "Ein"
        );
        // A trap a function sets stays set after it returns.
        assert_eq!(
            calls("h() { trap 'out+=H' ERR; }; h; false; trap - ERR"),
            "H"
        );
    }
}

mod returning {
    use super::*;

    fn sourced_file() -> (TempDir, String) {
        let dir = TempDir::new("return");
        let file = dir.path().join("r.sh");
        assert!(std::fs::write(&file, "out+=in; return 4; out+=no\n").is_ok());
        (dir, file.display().to_string())
    }

    #[test]
    fn return_ends_only_the_sourced_file() {
        let (_dir, file) = sourced_file();
        let src = format!(
            "out=; source {file}; out+=\" $?\"; f() {{ source {file}; out+=\" f$?\"; return 6; }}; f; out+=\" $?\""
        );
        assert_eq!(var(&src, "out"), "in 4in f4 6");
    }

    #[test]
    fn return_outside_function_or_source() {
        assert_eq!(var("return 3; s=$?", "s"), "2");
        assert_eq!(var("x=$(return 2; echo more); s=$?", "x"), "more");
    }

    #[test]
    fn return_code_wraps_to_a_byte() {
        assert_eq!(var("f() { return -1; }; f; s=$?", "s"), "255");
        assert_eq!(var("f() { return 257; }; f; s=$?", "s"), "1");
    }
}

/// `-h` and `--help` past the first argument are operands, not a request
/// for the help page.
mod help_flags {
    use super::*;

    #[test]
    fn getopts_sees_dash_h() {
        let src = "set -- -h -x; out=; n=0; while getopts hx o && ((n++ < 4)); do out+=$o; done";
        assert_eq!(var(src, "out"), "hx");
    }

    #[test]
    fn set_and_source_operands() {
        assert_eq!(var("set -- -h --help x; out=\"$*\"", "out"), "-h --help x");
        let dir = TempDir::new("help");
        let file = dir.path().join("a.sh");
        assert!(std::fs::write(&file, "out=\"$*\"\n").is_ok());
        let src = format!("source {} --help -x", file.display());
        assert_eq!(var(&src, "out"), "--help -x");
    }

    #[test]
    fn dash_h_is_an_invalid_option() {
        assert_eq!(var("type -h; s=$?", "s"), "2");
        assert_eq!(var("echo q | read -h; s=$?", "s"), "2");
    }
}

mod redirects {
    use super::*;

    #[test]
    fn quoted_glob_target_is_literal() {
        let dir = TempDir::new("redirect-glob");
        let d = dir.path().display();
        assert!(std::fs::write(dir.path().join("ab"), "orig").is_ok());
        run(&format!(": > {d}/a\\?; : > {d}/a'*'; : > {d}/c\"?\""));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("ab"))
                .ok()
                .as_deref(),
            Some("orig")
        );
        for name in ["a?", "a*", "c?"] {
            assert!(dir.path().join(name).exists(), "{name} not created");
        }
    }

    #[test]
    fn ambiguous_target_is_refused() {
        let dir = TempDir::new("redirect-ambiguous");
        let d = dir.path().display();
        let sh = run(&format!("f='{d}/x {d}/y'; : > $f; s=$?"));
        assert_ne!(sh.env.get("s").as_deref(), Some("0"));
        assert!(!dir.path().join("x").exists());
    }
}

mod children {
    use super::*;

    /// Whether process `pid` has exited and not been reaped.
    fn is_zombie(pid: &str) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
            // `pid (comm) state ...`; comm may hold spaces.
            stat.rsplit_once(')')
                .is_some_and(|(_, rest)| rest.split_whitespace().next() == Some("Z"))
        })
    }

    #[test]
    fn finished_children_are_reaped() {
        let (shell, _) = run_status(
            "pids=; for i in 1 2 3 4 5 6 7 8 9 10 11 12; do true & pids+=\" $!\"; done; \
             for i in 1 2 3 4 5 6; do : <(true); pids+=\" $!\"; done; sleep 0.3; : $(true)",
        );
        let pids = shell.env.get("pids").unwrap_or_default();
        assert_eq!(pids.split_whitespace().count(), 18);
        let left: Vec<&str> = pids.split_whitespace().filter(|p| is_zombie(p)).collect();
        assert!(left.is_empty(), "not reaped: {left:?}");
    }

    #[test]
    fn wait_for_a_process_substitution() {
        assert_eq!(var("cat <(exit 5) >/dev/null; wait $!; s=$?", "s"), "5");
        assert_eq!(var(": <(sleep 0.1; exit 6); wait $!; s=$?", "s"), "6");
    }
}

/// With standard input closed, a new pipe gets fd 0: it must survive being
/// put in place. Closed only inside `$(...)`, so the tests keep theirs.
mod closed_stdin {
    use super::*;

    #[test]
    fn pipes_here_documents_and_substitutions() {
        assert_eq!(var("x=$(exec 0<&-; echo hi | cat)", "x"), "hi");
        assert_eq!(var("x=$(exec 0<&-; cat <<EOF\ndoc\nEOF\n)", "x"), "doc");
        assert_eq!(var("x=$(exec 0<&-; y=$(echo sub); echo $y)", "x"), "sub");
    }
}

/// Recursion that input controls ends in an error, not a stack overflow.
mod recursion {
    use super::*;

    /// Checks that `nest(10)` runs, and that `nest(deep)` fails rather than
    /// overflowing the stack (which would abort every test).
    fn fails_only_when_deep(deep: usize, nest: impl Fn(usize) -> String) {
        let (_, shallow) = run_status(&nest(10));
        assert!(
            shallow.is_ok_and(crate::jobs::ExitStatus::is_success),
            "{}",
            nest(10)
        );
        let (_, status) = run_status(&nest(deep));
        assert!(status.is_err() || status.is_ok_and(|s| !s.is_success()));
    }

    #[test]
    fn function_calling_itself() {
        fails_only_when_deep(1_000_000, |n| {
            format!("n=0; f() {{ if ((n++ < {n})); then f; fi; }}; f")
        });
    }

    #[test]
    fn eval_calling_itself() {
        // In a subshell: an error in `eval` exits the shell.
        assert_eq!(var("(e='eval \"$e\"'; eval \"$e\"); s=$?", "s"), "1");
    }

    #[test]
    fn nested_cond() {
        fails_only_when_deep(50_000, |n| {
            format!("[[ {}a{} ]]", "( ".repeat(n), " )".repeat(n))
        });
        fails_only_when_deep(100_000, |n| format!("[[ {}a ]]", "! ".repeat(n)));
    }

    #[test]
    fn power_chain() {
        fails_only_when_deep(100_000, |n| format!("x=$(({}1))", "2**".repeat(n)));
    }

    #[test]
    fn nested_command_substitution() {
        fails_only_when_deep(30_000, |n| format!("x={}{}", "$(".repeat(n), ")".repeat(n)));
    }

    #[test]
    fn many_braces() {
        assert!(crate::brace::expand(&format!("{}x", "{,}".repeat(20_000))).is_none());
        assert_eq!(crate::brace::expand("{a,b}{1,2}").map(|w| w.len()), Some(4));
    }
}

mod temp_files {
    use std::os::unix::fs::PermissionsExt;

    use crate::builtins::history::create_private_temp;

    #[test]
    fn private_and_unpredictable() {
        let a = create_private_temp("test", "one");
        let b = create_private_temp("test", "two");
        assert!(a.is_ok() && b.is_ok(), "cannot create temporary files");
        let (Ok(a), Ok(b)) = (a, b) else { return };
        assert_ne!(a, b);
        let mode = std::fs::metadata(&a).map(|m| m.permissions().mode() & 0o777);
        assert_eq!(mode.ok(), Some(0o600));
        assert_eq!(std::fs::read_to_string(&b).ok().as_deref(), Some("two"));
        let _ = std::fs::remove_file(a);
        let _ = std::fs::remove_file(b);
    }
}

mod prompt_git {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::repl::git;

    #[test]
    fn fifo_dot_git_does_not_block() {
        let _lock = one_at_a_time();
        let dir = TempDir::new("git-fifo");
        let made = Command::new("mkfifo").arg(dir.path().join(".git")).status();
        assert!(made.is_ok_and(|s| s.success()));
        let start = Instant::now();
        assert_eq!(git::info(dir.path(), false, &Env::from_process()), None);
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn status_does_not_run_fsmonitor() {
        let _lock = one_at_a_time();
        if !has_program("git") {
            return;
        }
        let dir = TempDir::new("git-fsmonitor");
        let marker = dir.path().join("ran");
        let git = |args: &[&str]| {
            Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .output()
                .is_ok_and(|o| o.status.success())
        };
        assert!(git(&["init", "-q"]));
        let hook = format!("touch {}; false", marker.display());
        assert!(git(&["config", "core.fsmonitor", &hook]));
        let info = git::info(dir.path(), true, &Env::from_process());
        assert!(info.is_some());
        assert!(
            !marker.exists(),
            "git status ran the repository's fsmonitor"
        );
    }

    #[test]
    fn status_marks() {
        let mut info = git::Info {
            branch: "main".to_owned(),
            ..git::Info::default()
        };
        git::parse_status(
            "# branch.oid abc\n# branch.head main\n# branch.ab +2 -1\n\
             1 .M N... 100644 100644 100644 a b file\n\
             1 A. N... 000000 100644 100644 a b new\n? junk\n",
            &mut info,
        );
        assert_eq!(info.render(), "main *+?↑2↓1");
    }
}

mod highlighting {
    use crate::repl::highlight::{Lookup, Styles, render, scan};

    struct NoCommands;

    impl Lookup for NoCommands {
        fn command_exists(&self, _: &str) -> bool {
            false
        }
        fn home(&self) -> Option<&str> {
            None
        }
    }

    /// Every prefix of lines a user could be typing: none may panic.
    #[test]
    fn partial_lines_with_multibyte_text() {
        let styles = Styles {
            styles: Default::default(),
            suggestion: String::new(),
        };
        for line in [
            "echo `é",
            "echo `é` ü",
            "x=\"é$(ü `ö",
            "a 'é\\` \"${ü:-`é}\" <(é",
            "[[ é =~ (ü|`ö) ]] && é",
        ] {
            for (cut, _) in line.char_indices().chain([(line.len(), ' ')]) {
                let part = &line[..cut];
                let found = scan(part, &NoCommands);
                let _ = render(part, 0, part.len(), &found, &styles);
            }
        }
    }
}

mod history_expansion {
    use crate::repl::histexpand::expand;

    fn expanded(line: &str) -> Option<String> {
        let history = ["echo first".to_owned(), "ls -l /tmp".to_owned()];
        expand(line, &history).ok().flatten().map(|e| e.line)
    }

    #[test]
    fn parameters_are_not_references() {
        assert_eq!(expanded("sleep 1 & echo $!; wait $!"), None);
        assert_eq!(expanded("echo ${!prefix*} ${!name}"), None);
    }

    #[test]
    fn references_still_expand() {
        assert_eq!(expanded("echo !!").as_deref(), Some("echo ls -l /tmp"));
        assert_eq!(expanded("cat !$").as_deref(), Some("cat /tmp"));
        assert_eq!(expanded("!e").as_deref(), Some("echo first"));
    }
}

mod manpage {
    use crate::repl::manpage::{option_words, parse, synopsis, takes_operands};

    fn words(text: &str) -> Vec<(Vec<String>, String)> {
        parse(text).into_iter().map(|o| (o.words, o.what)).collect()
    }

    fn w(list: &[&str], what: &str) -> (Vec<String>, String) {
        (
            list.iter().map(|&s| s.to_owned()).collect(),
            what.to_owned(),
        )
    }

    #[test]
    fn tp_tags() {
        let page = ".TP\n\\fB\\-l\\fR, \\fB\\-\\-long\\fR\nDisplay detailed information.\n\
                    .TP\n\\fB\\-T\\fR, \\fB\\-\\-tabsize\\fR \\fI<COLS>\\fR\nAssume tab stops.\n";
        assert_eq!(
            words(page),
            [
                w(&["-l", "--long"], "Display detailed information"),
                w(&["-T", "--tabsize"], "Assume tab stops")
            ]
        );
    }

    #[test]
    fn pp_tags_from_asciidoc() {
        let page = ".PP\n\\fB\\-a\\fR, \\fB\\-\\-all\\fR\n.RS 4\nStage files. More text.\n.RE\n\
                    .PP\nSome prose\n";
        assert_eq!(words(page), [w(&["-a", "--all"], "Stage files")]);
    }

    #[test]
    fn mdoc_items() {
        let page = ".It Fl B Ar bind_interface\nBind to the address of\n.Ar bind_interface\n\
                    on the host.\n.It Fl 4\nForces IPv4.\n";
        assert_eq!(
            words(page),
            [
                w(&["-B"], "Bind to the address of bind_interface on the host"),
                w(&["-4"], "Forces IPv4")
            ]
        );
    }

    #[test]
    fn tags_before_an_indent() {
        let page = ".SS OPTIONS\n\\fB\\-s\\fP, \\fB\\-\\-case\\-sensitive\\fP\n.RS 4\n\
                    Search case sensitively.\n.RE\n.TP\n.BR \\-R \", \" \\-\\^\\-deref\nFollow links.\n";
        assert_eq!(
            parse(page)
                .into_iter()
                .map(|o| (o.tag, o.what))
                .collect::<Vec<_>>(),
            [
                (
                    "-s, --case-sensitive".to_owned(),
                    "Search case sensitively".to_owned()
                ),
                ("-R, --deref".to_owned(), "Follow links".to_owned())
            ]
        );
    }

    #[test]
    fn ip_tags() {
        let page = ".IP \"\\-a, \\-\\-append\"\nAppend to the file.\n.IP DICT\nDictionaries.\n";
        assert_eq!(words(page), [w(&["-a", "--append"], "Append to the file")]);
    }

    #[test]
    fn operands() {
        assert!(!takes_operands(
            "clear [ -x ] [ -T terminal-type ] clear -V",
            "clear"
        ));
        assert!(takes_operands("ls [OPTION]... [FILE]...", "ls"));
        assert!(!takes_operands("pwd [OPTIONS]", "pwd"));
        assert!(takes_operands("cd [OPTIONS] [DIR]", "cd"));
        assert!(takes_operands(
            "git commit [-a | --interactive] [-m <msg>] [--] [<pathspec>...]",
            "git-commit"
        ));
        let mdoc = ".Sh SYNOPSIS\n.Nm ssh\n.Op Fl 46A\n.Op Fl B Ar bind_interface\n.Ar destination\n.Sh DESCRIPTION\nx\n";
        assert!(takes_operands(&synopsis(mdoc), "ssh"));
        let none = ".Sh SYNOPSIS\n.Nm true\n.Op Fl v\n.Sh DESCRIPTION\n";
        assert!(!takes_operands(&synopsis(none), "true"));
    }

    #[test]
    fn values_are_not_part_of_the_word() {
        assert_eq!(option_words("--color[=WHEN]"), ["--color"]);
        assert_eq!(option_words("--format=FORMAT, -f"), ["--format", "-f"]);
        assert_eq!(option_words("- (a dash)"), Vec::<String>::new());
    }
}
