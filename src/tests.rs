//! The shell's tests, in one place. Scripts run in-process through
//! [`crate::eval::Shell::run_source`] and are checked through the variables they set,
//! so nothing here depends on the shell's own output; the rest call the
//! function under test directly.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::env::Env;
use crate::eval::Shell;

/// A fresh, empty directory, removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        // Not `temp_dir`, which holds the environment's lock while it reads:
        // a shell forked meanwhile by another test could never take it.
        let dir = PathBuf::from(format!("/tmp/swagsh-test-{}-{name}", std::process::id()));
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
///
/// The lock does not cover tests that only open files, so shell code that
/// opens, closes or tests a numbered descriptor (`exec 3<&-`, `read -u 9`)
/// runs in `$( )`: in the test process it would close another thread's
/// file, which aborts the run.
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

fn all(sh: &Shell, want: &[(&str, &str)]) {
    for (name, value) in want {
        assert_eq!(sh.env.get(name).as_deref(), Some(*value), "{name}");
    }
}

fn has_program(name: &str) -> bool {
    Command::new(name).arg("--version").output().is_ok()
}

mod parsing {
    use super::*;

    #[test]
    fn backslashes_at_the_edges() {
        assert_eq!(var("x=a\\", "x"), "a\\");
        assert_eq!(
            var("printf -v x '[%s]' {Z..a}", "x"),
            "[Z][[][][]][^][_][`][a]"
        );
    }

    // As in bash, an extended pattern goes on past a newline to its `)`,
    // and input that ends first is incomplete, not text.
    #[test]
    fn extglob_group_ends_at_its_paren() {
        let err = crate::parser::parse("echo @(a|b").err();
        assert!(err.is_some_and(|e| e.incomplete));
        let sh = run("case 'a\nb' in @(x|a\nb)) m=yes;; esac");
        assert_eq!(sh.env.get("m").as_deref(), Some("yes"));
    }

    // As in bash, brace expansion waits for the word to run: one that never
    // runs costs nothing, however many words it would make.
    #[test]
    fn brace_expansion_waits_for_the_word_to_run() {
        let src = format!("f() {{ echo {}; }}; ok=1", "{a,b}".repeat(40));
        assert_eq!(var(&src, "ok"), "1");
        let sh =
            run("g() { s=; for i in {1..3}{a,b}; do s+=$i; done; }; g; g; set +B; t=$(echo {x,y})");
        assert_eq!(sh.env.get("s").as_deref(), Some("1a1b2a2b3a3b"));
        assert_eq!(sh.env.get("t").as_deref(), Some("{x,y}"));
    }

    #[test]
    fn reserved_words_and_negations() {
        let sh = run(
            "out=; for i in if then fi do { }; do out+=$i; done; ! ! true; a=$?; ! ! ! true; b=$?; \
             ! time true 2>/dev/null; c=$?",
        );
        for (name, want) in [("out", "ifthenfido{}"), ("a", "0"), ("b", "1"), ("c", "1")] {
            assert_eq!(sh.env.get(name).as_deref(), Some(want), "{name}");
        }
    }

    #[test]
    fn heredoc_body_before_cond_is_not_run() {
        let sh = run("read -r v <<EOF; [[ -n a ]] && w=t\nbody\nEOF\nafter=$?\n");
        assert_eq!(sh.env.get("v").as_deref(), Some("body"));
        assert_eq!(sh.env.get("w").as_deref(), Some("t"));
        assert_eq!(sh.env.get("after").as_deref(), Some("0"));
    }

    // Text expanded only when it is used: its substitutions are found then.
    #[test]
    fn backticks_in_heredocs_and_arithmetic() {
        for (body, want) in [
            ("a `echo hi` b", "a hi b"),
            ("`echo \"q  q\"` `echo '\"'`", "q  q \""),
            ("\\`echo no\\` `echo \\`echo nested\\``", "`echo no` nested"),
            ("`echo a\necho b\necho`|", "a\nb|"),
            ("$((`echo 1`+2)) ${nope:-`echo d`}", "3 d"),
            ("`false`$?", "1"),
        ] {
            let src = format!("read -r -d '' v <<X\n{body}\nX\n");
            assert_eq!(var(&src, "v"), want, "{body}");
        }
        assert_eq!(var("read -r v <<'X'\n`echo no`\nX\n", "v"), "`echo no`");
        let sh = run(
            "a=$(( `echo 3` * `echo \\`echo 4\\`` )); (( b = `echo 5` )); s=abcdef; c=${s:`echo 1`:`echo 2`}; \
             arr=(1 2 3); d=${arr[`echo 1`]}; e=; for ((i=`echo 0`; i<`echo 2`; i++)); do e+=$i; done",
        );
        for (name, want) in [
            ("a", "12"),
            ("b", "5"),
            ("c", "bc"),
            ("d", "2"),
            ("e", "01"),
        ] {
            assert_eq!(sh.env.get(name).as_deref(), Some(want), "{name}");
        }
    }

    #[test]
    fn braces_quoted_in_a_double_quoted_expansion() {
        for (word, want) in [
            (r#""${n:-a\}b\}}""#, "a}b}"),
            (r#""${n:-\\}\{}""#, r"\\{}"),
            (r#""${n:-"\}"\$}""#, "}$"),
            (r#""${n:-$(echo '\}')`echo '\}'`${n:-\}}}""#, "\\}\\}}"),
            (r#""a\}""#, "a\\}"),
            (r#""${x%'}'*}${x#*"}"}""#, "ab"),
            (r#""${x%\}*}${x##*'}'}""#, "ab"),
            (r#""${n:-it's}""#, "it's"),
            (r#""${#x}'${##'}'}'""#, "3'0'"),
        ] {
            assert_eq!(var(&format!("x='a}}b'; v={word}"), "v"), want, "{word}");
        }
    }

    #[test]
    fn and_or_needs_a_command_after_it() {
        for src in ["a && ; b", "a || & b", "a && b || ;", "a | ; b"] {
            assert!(crate::parser::parse(src).is_err(), "{src}");
        }
        assert!(crate::parser::parse("a &&").is_err_and(|e| e.incomplete));
        assert!(crate::parser::parse("a &&\n\nb || ! c &").is_ok());
    }

    // A value holding backticks is text, not commands to run.
    #[test]
    fn backticks_in_values_do_not_run() {
        let sh = run(
            "v='`echo 5`'; read -r a <<X\n$v\nX\np='\\w'; PWD='/`echo x`'; b=${p@P}\n\
             c=ok; c=$((v))\nd=$?",
        );
        for (name, want) in [
            ("a", "`echo 5`"),
            ("b", "/`echo x`"),
            ("c", "ok"),
            ("d", "1"),
        ] {
            assert_eq!(sh.env.get(name).as_deref(), Some(want), "{name}");
        }
    }

    #[test]
    fn substitutions_in_heredocs_report_errors_and_expand_aliases() {
        for sub in ["$(if)", "`if`"] {
            let src = format!("e=$(cat 2>&1 <<X\n[{sub}] $?\nX\n)");
            let err = var(
                &format!("exec_err=$({{ {src}; }} 2>&1; echo \"$e\")"),
                "exec_err",
            );
            assert!(err.contains("command substitution: "), "{sub}: {err}");
            assert!(err.ends_with("[] 2"), "{sub}: {err}");
        }
        let src = "alias hi='echo aliased'\nread -r v <<X\n$(hi) `hi`\nX\n";
        assert_eq!(var(src, "v"), "aliased aliased");
        assert_eq!(var("v=kept; read -r v <<X\n`echo\nX\ns=$?", "v"), "kept");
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

    // As in bash, a line continuation is gone before anything reads past
    // it: after a `$`, and inside the brackets of an extended pattern.
    #[test]
    fn line_continuations_are_gone_first() {
        assert_eq!(var("x=$\\\n'a\\tb'$\\\n\"y\"", "x"), "a\tby");
        let sh = run("case ab in @(a\\\nb)) m=yes;; esac");
        assert_eq!(sh.env.get("m").as_deref(), Some("yes"));
    }

    // Inside `$(...)` a `$'...'` ends at its unescaped `'`, and `$$` is one
    // parameter, as the lexer reads them.
    #[test]
    fn substitutions_are_measured_as_lexed() {
        assert_eq!(var(r"x=$(echo $'a\'b')", "x"), "a'b");
        assert!(crate::parser::parse("echo \"$(echo $$(echo)\"").is_err());
        let heredoc = "x=$(echo {a,b}$(cat <<E\x01\nE\x01\n))";
        assert_eq!(var(heredoc, "x"), "a b");
    }
}

mod unparse {
    use crate::ast::{BraceWords, Braced, Command, Program, Word};
    use crate::lexer::{Lexer, Token};

    /// The first word of `src` and the offset it ends at. `{`, `}` and `!`
    /// are lexed as reserved words, which the parser takes back as text.
    fn first_word(src: &str) -> Option<(String, usize)> {
        let mut lexer = Lexer::new(src);
        let raw = match lexer.next_token().ok()? {
            Token::Word(raw) => raw,
            Token::LBrace => "{".to_owned(),
            Token::RBrace => "}".to_owned(),
            Token::Bang => "!".to_owned(),
            _ => return None,
        };
        Some((raw, lexer.offset()))
    }

    /// A brace word lexed as `raw`, printed.
    fn print_braced(raw: &str) -> String {
        crate::unparse::word(&Word::Braced(Box::new(Braced {
            raw: raw.to_owned(),
            plain: Word::Literal(String::new()),
            words: BraceWords::default(),
        })))
    }

    /// Whether the first word of `src` prints as text that lexes back to
    /// it, whatever follows: or, when printing quotes a `name[` that would
    /// read on past the word, to a word that prints the same.
    fn prints_back(src: &str) -> bool {
        let Some((raw, _)) = first_word(src) else {
            return true;
        };
        let printed = print_braced(&raw);
        ["", "\n", " ]=1 }", "\n}\n)", " x'\n"].iter().all(|after| {
            let again = first_word(&format!("{printed}{after}"));
            again.is_some_and(|(again, end)| {
                end == printed.len()
                    && (again == raw
                        || printed != crate::lexer::unlex_word(&raw)
                            && print_braced(&again) == printed)
            })
        })
    }

    /// Every word of up to four characters, one of each kind the lexer tells
    /// apart, and longer words of the pieces it treats specially, alone or
    /// in brackets, print back.
    #[test]
    fn brace_words_print_as_they_were_lexed() {
        let chars = [
            "a", "{", "}", "$", "(", ")", "[", "]", "=", "'", "\"", "\\", "`", "@", "\x01", "\x02",
            "\x03", "\n", " ", "<", "#", "x", "2", "é",
        ];
        let mut src = String::new();
        let mut each = |len: usize, mut n: usize| {
            src.clear();
            for _ in 0..len {
                src.push_str(chars[n % chars.len()]);
                n /= chars.len();
            }
            assert!(prints_back(&src), "{src:?}");
        };
        for len in 1..=4 {
            for n in 0..chars.len().pow(u32::try_from(len).unwrap_or(0)) {
                each(len, n);
            }
        }
        let pieces = [
            "{a,b}",
            "$$",
            "${x}",
            "${a\x01}",
            "$(echo \x02)",
            "$((1))",
            "`b`",
            "`\\``",
            "'q'",
            "''",
            "'\x01'",
            "$'c\\'d'",
            "$'\\x01'",
            "\"$(\"x\")\"",
            "\"\\\x01\"",
            "\\\x01",
            "\0",
            "@(a|b)",
            "x=",
            "<(x)",
            "$\"x\"",
            "$\\\n'a'",
            "a[",
            "$(cat <<\x01\n\x01\n)",
        ];
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            usize::try_from(seed % n as u64).unwrap_or(0)
        };
        for _ in 0..20_000 {
            let src: String = (0..=next(6))
                .map(|_| {
                    let n = next(pieces.len() + chars.len());
                    pieces
                        .get(n)
                        .copied()
                        .unwrap_or_else(|| chars[n - pieces.len()])
                })
                .collect();
            // In the brackets of a subscript or an extended pattern, too.
            for word in [format!("a[{src} ]=1"), format!("@({src}|x)"), src] {
                assert!(prints_back(&word), "{word:?}");
            }
        }
    }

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

    /// The body of `f` as printed, one line per command.
    fn body_lines(body: &str) -> Vec<String> {
        // Unparsed, it prints nothing, which no test expects.
        let printed = round_trip(body).unwrap_or_default();
        printed
            .lines()
            .skip(2)
            .map(|l| l.trim().to_owned())
            .filter(|l| l != "}")
            .collect()
    }

    #[test]
    fn descriptor_variables_are_kept() {
        assert_eq!(
            body_lines("exec {fd}>/dev/null; echo x {o}>&2; exec {r}<&0; cat {h}<<<w"),
            [
                "exec {fd}>/dev/null",
                "echo x {o}>&2",
                "exec {r}<&0",
                "cat {h}<<<w"
            ]
        );
    }

    // Quoting would make the pattern's or regex's `(`, `|`, `*` and `{2}`
    // match themselves.
    #[test]
    fn conditional_patterns_stay_bare() {
        assert_eq!(
            body_lines(
                "[[ x =~ ^x+$ ]]; [[ ab == @(a|b)* ]]; [[ aa =~ a{2} ]]; [[ x == \\$y ]]; [[ x == a\\ b ]]"
            ),
            [
                "[[ x =~ ^x+$ ]]",
                "[[ ab == @(a|b)* ]]",
                "[[ aa =~ a{2} ]]",
                "[[ x == '$'y ]]",
                "[[ x == a' 'b ]]"
            ]
        );
        assert_eq!(body_lines("[[ ! (a || b) ]]"), ["[[ ! ( a || b ) ]]"]);
    }

    #[test]
    fn background_command_in_a_condition() {
        assert_eq!(
            body_lines("if true & false; then :; fi"),
            ["if true & false; then", ":", "fi"]
        );
    }

    // A brace word prints as written, its braces bare, so that `set +B`
    // still applies to it and bash reads it back the same.
    #[test]
    fn brace_words_print_as_written() {
        assert_eq!(
            round_trip(r"echo {a,b} {,$}x {,$}\n x{1..3}").as_deref(),
            Some("f () \n{ \n    echo {a,b} {,$}x {,$}\\n x{1..3}\n}")
        );
        let src = r#"f() { echo {,$}x {,$}\n {a,b}; }; x=X; eval "$(declare -f f)"; a=$(f)"#;
        assert_eq!(super::var(src, "a"), "x X n $n a b");
    }

    // `$${a,b}` keeps its braces (they start a `${...}` to brace
    // expansion) and `${$}{a,b}` expands them, though both parse alike.
    #[test]
    fn pid_before_braces_prints_as_it_expands() {
        assert_eq!(
            round_trip("echo $${a,b}{x,y} ${$}{a,b}").as_deref(),
            Some("f () \n{ \n    echo $${a,b}{x,y} ${$}{a,b}\n}")
        );
        assert!(round_trip("{,$}{,$}\x18${$m$,$}{,}\x18$${,$}{").is_some());
    }

    // An array item starting with a `[` it does not close has that `[`
    // quoted: else it reads on to a `]=` later on the line.
    #[test]
    fn array_items_keep_their_brackets_to_themselves() {
        assert_eq!(
            round_trip("a=([\x03(]=)]=").as_deref(),
            Some("f () \n{ \n    a=('[\x03(]=') ]=\n}")
        );
        let src = r#"f() { b=(\[{c,d} \[{e,f}]=x); }; eval "$(declare -f f)"; f; c="${b[*]}""#;
        assert_eq!(super::var(src, "c"), "[c [d [e]=x [f]=x");
    }

    // A word ending in `)` is set off from a `)` printed after it, with
    // which its `$((...) )` would read as arithmetic.
    #[test]
    fn closing_parens_keep_apart() {
        let word = r#"{a,b}$(( echo "(" ) )"#;
        for (src, printed) in [
            (format!("x=({word} )"), format!("x=({word} )")),
            (
                format!("echo $(echo {word} )"),
                format!("echo $(echo {word} )"),
            ),
            (
                format!("cat <(echo {word} )"),
                format!("cat <(echo {word} )"),
            ),
            (
                "echo $( (echo) )".to_owned(),
                "echo $( (\n    echo\n) )".to_owned(),
            ),
        ] {
            assert_eq!(
                round_trip(&src),
                Some(format!("f () \n{{ \n    {printed}\n}}"))
            );
        }
        assert_eq!(
            super::var(&format!("x=({word} ); y=\"${{x[*]}}\""), "y"),
            "a( b("
        );
    }

    // `coproc name` is only for a compound command, and a function's own
    // name would be taken for the coprocess's.
    #[test]
    fn coproc_names_only_what_can_have_one() {
        for (src, printed) in [
            ("coproc { a; }", "coproc COPROC { \n        a\n    }"),
            ("coproc [[ a ]]", "coproc [[ a ]]"),
            (
                "coproc function g { a; }",
                "coproc function g () \n    { \n        a\n    }",
            ),
            ("coproc >x a while", "coproc a 'while' >x"),
        ] {
            assert_eq!(
                round_trip(src),
                Some(format!("f () \n{{ \n    {printed}\n}}"))
            );
        }
    }

    // Redirections are printed last, which can put a word where it would be
    // read as something else.
    #[test]
    fn words_after_a_redirection_stay_words() {
        for (src, printed) in [
            ("time >x -p", "time '-p' >x"),
            ("[[ !< a ]]", "[[ '!' < a ]]"),
            ("[[ ]]< a ]]", "[[ ']]' < a ]]"),
        ] {
            assert_eq!(
                round_trip(src),
                Some(format!("f () \n{{ \n    {printed}\n}}"))
            );
        }
    }

    // The parentheses of a regular expression still group when a blank
    // beside them has to be quoted.
    #[test]
    fn regex_groups_stay_unquoted() {
        assert_eq!(
            round_trip("[[ $x =~ ^(a b|c)$ ]]").as_deref(),
            Some("f () \n{ \n    [[ ${x} =~ ^(a' 'b|c)$ ]]\n}")
        );
        let src = r#"f() { [[ $1 =~ ^(a b|c)$ ]]; }; eval "$(declare -f f)"; f "a b"; a=$?"#;
        assert_eq!(super::var(src, "a"), "0");
    }

    #[test]
    fn nested_subscripts_print_in_linear_time() {
        let src = format!("{}1{}", "a[$(".repeat(40), ")]=2".repeat(40));
        assert!(round_trip(&src).is_some());
    }

    // A brace word prints as the lexer read it, whatever follows a `$` or
    // `}` in it, so the text the braces leave is what was written. Only
    // `$"..."` changes, to the `"..."` it is read as.
    #[test]
    fn brace_words_print_their_quotes_and_substitutions_as_written() {
        let words = r#"{a,b}$`echo x` {a,$}`echo '\y'` }"""a"{,} $\a"a"""""{aa,b}"#;
        assert_eq!(
            round_trip(&format!(r#"echo {words} $""'b'{{,}}"#)),
            Some(format!("f () \n{{ \n    echo {words} \"\"'b'{{,}}\n}}"))
        );
        let src = format!(r#"f() {{ echo {words} $""'b'{{,}}; }}; eval "$(declare -f f)"; a=$(f)"#);
        assert_eq!(
            super::var(&src, "a"),
            r"a$x b$x a\y $\y }a }a $aaaa $aab b b"
        );
    }

    // A word starting with `#` (brace expansion can make one) is quoted,
    // or it reads back as a comment.
    #[test]
    fn leading_hash_is_quoted() {
        assert_eq!(
            round_trip("echo {,#}x").as_deref(),
            Some("f () \n{ \n    echo {,#}x\n}")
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
            Some("f () \n{ \n    echo {h[,x]=1}\n}")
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
            Some("f () \n{ \n    {f=,i}\n}")
        );
        assert_eq!(
            round_trip("export {a=,b}").as_deref(),
            Some("f () \n{ \n    export {a=,b}\n}")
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
            Some("f () \n{ \n    {,$}${\x03A()}\n}")
        );
    }

    // A backtick body in an extended pattern or a subscript is lexed as
    // one, not as more of the word: its quotes stay its own.
    #[test]
    fn backticks_in_extglob_and_subscript() {
        assert_eq!(
            round_trip("{,}+($`echo '\x02'`)").as_deref(),
            Some("f () \n{ \n    {,}+($`echo '\x02'`)\n}")
        );
        let src = "declare -A a; a[`echo ']'`]=x; k=${!a[@]}; shopt -s extglob\n\
                   case 'a)' in +(`echo 'a)'`)) b=y;; esac";
        let sh = super::run(src);
        assert_eq!(sh.env.get("k").as_deref(), Some("]"));
        assert_eq!(sh.env.get("b").as_deref(), Some("y"));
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

    /// A file is read a block at a time; what `-n` leaves stays for the
    /// next reader, and a NUL drops the rest of its line, newline and all.
    #[test]
    fn mapfile_leaves_the_rest_of_a_file() {
        let dir = TempDir::new("mapfile");
        let path = dir.path().join("in");
        let numbers = (1..=3000)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(std::fs::write(&path, format!("a\nd\0x\n{numbers}\n")).is_ok());
        let src = format!(
            "{{ mapfile -n 2 f; mapfile -t -s 1 g; }} < '{}'; x=\"${{f[0]}}|${{f[1]}}|${{#g[@]}}|${{g[0]}}|${{g[2998]}}\"",
            path.display()
        );
        assert_eq!(var(&src, "x"), "a\n|d|2999|2|3000");
    }
}

mod read_builtin {
    use super::*;

    #[test]
    fn nul_delimited() {
        let src =
            "out=; while IFS= read -r -d '' f; do out+=\"[$f]\"; done < <(printf 'a b\\0c\\0')";
        assert_eq!(var(src, "out"), "[a b][c]");
    }

    #[test]
    fn reply_keeps_the_line_whole() {
        assert_eq!(var("read <<< '  x y  '; v=\"[$REPLY]\"", "v"), "[  x y  ]");
        assert_eq!(var("read v <<< '  x  '", "v"), "x");
    }

    #[test]
    fn escaped_backslash_before_newline() {
        // `a\\` then a newline: the backslash is escaped, the newline ends.
        assert_eq!(var("read x < <(printf 'a\\\\\\\\\\nb\\n')", "x"), "a\\");
        assert_eq!(var("read x < <(printf 'a\\\\\\nb\\n')", "x"), "ab");
    }

    #[test]
    fn counts_timeouts_and_descriptors() {
        let sh = run(
            "read -n 3 a <<< abcdef; read -N 4 b < <(printf 'ab\\ncd'); read -n 2 c <<< héllo; \
             read -t 0.05 d < <(sleep 1); t=$?; e=$(exec 4<<< four; read -u 4 e; echo $e); \
             u=$(exec 9<&-; read -u 9 f; echo $?)",
        );
        for (name, want) in [
            ("a", "abc"),
            ("b", "ab\nc"),
            ("c", "hé"),
            ("t", "142"),
            ("e", "four"),
            ("u", "1"),
        ] {
            assert_eq!(sh.env.get(name).as_deref(), Some(want), "{name}");
        }
    }
}

mod positional {
    use super::*;

    #[test]
    fn star_joins_with_the_first_ifs_character() {
        let sh = run(
            "set -- a b; IFS=,; q=\"$*\"; u=$*; b=\"${*}\"; IFS=; e=\"$*\"; unset IFS; d=\"$*\"; at=$@",
        );
        for (name, want) in [
            ("q", "a,b"),
            ("u", "a,b"),
            ("b", "a,b"),
            ("e", "ab"),
            ("d", "a b"),
            ("at", "a b"),
        ] {
            assert_eq!(sh.env.get(name).as_deref(), Some(want), "{name}");
        }
    }
}

mod arithmetic {
    use super::*;

    #[test]
    fn values_are_expressions() {
        let sh = run(
            "x=3+4; a=$((x*2)); n=b; b=5; c=$((n+1)); y='z=3'; d=$((y)); e=$z; arr=('1+1' 2); f=$((arr[0]*3)); h=0x1f; g=$((h))",
        );
        for (name, want) in [
            ("a", "14"),
            ("c", "6"),
            ("d", "3"),
            ("e", "3"),
            ("f", "6"),
            ("g", "31"),
        ] {
            assert_eq!(sh.env.get(name).as_deref(), Some(want), "{name}");
        }
    }

    #[test]
    fn a_value_naming_itself_fails() {
        assert_eq!(var("c=c; (: $((c))); s=$?", "s"), "1");
        assert_eq!(var("g='1+'; (: $((g))); s=$?", "s"), "1");
    }
}

mod scopes {
    use super::*;

    #[test]
    fn a_local_starts_unset_and_ends_with_its_function() {
        let sh = run(
            "y=outer; declare -i n=1; g() { local y; a=\"[${y-unset}]\"; local -r r=1; local n; n=1+1; b=$n; }; g; r=2; \
             readonly ro=1; h() { local ro; }; h; c=$?",
        );
        for (name, want) in [
            ("a", "[unset]"),
            ("y", "outer"),
            ("b", "1+1"),
            ("r", "2"),
            ("c", "1"),
        ] {
            assert_eq!(sh.env.get(name).as_deref(), Some(want), "{name}");
        }
    }

    #[test]
    fn exporting_an_unset_name_leaves_it_unset() {
        let sh = run(
            "unset z; export z; a=${z-unset}; b=$(sh -c 'echo ${z-unset}'); z=5; c=$(sh -c 'echo $z')",
        );
        for (name, want) in [("a", "unset"), ("b", "unset"), ("c", "5")] {
            assert_eq!(sh.env.get(name).as_deref(), Some(want), "{name}");
        }
    }

    #[test]
    fn builtins_do_not_write_readonly_variables() {
        let sh = run("readonly opt=k p=1; getopts a opt -a; a=$?; sleep 0 & wait -n -p p; b=$?");
        for (name, want) in [("a", "2"), ("opt", "k"), ("b", "1"), ("p", "1")] {
            assert_eq!(sh.env.get(name).as_deref(), Some(want), "{name}");
        }
    }

    #[test]
    fn declare_g_reaches_past_a_local() {
        let sh = run("x=0; f() { local x=1; declare -g x=2; a=$x; }; f; \
             k() { local q=1; m; }; m() { local q=2; declare -g q=9; b=$q; }; k");
        for (name, want) in [("a", "1"), ("x", "2"), ("b", "2"), ("q", "9")] {
            assert_eq!(sh.env.get(name).as_deref(), Some(want), "{name}");
        }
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
    fn ampersand_in_a_replacement() {
        let src = r#"x=abc; v='&'; a="${x/b/[&]}|${x//[ac]/(&)}|${x/b/\&}|${x/b/"&"}|${x/b/'&'}|${x/b/$v}|${x/b/"$v"}"; shopt -u patsub_replacement; b=${x/b/<&>}"#;
        let sh = run(src);
        assert_eq!(
            sh.env.get("a").as_deref(),
            Some("a[b]c|(a)b(c)|a&c|a&c|a&c|abc|a&c")
        );
        assert_eq!(sh.env.get("b").as_deref(), Some("a<&>c"));
    }

    #[test]
    fn quoted_pattern_characters_match_themselves() {
        let src = "shopt -s extglob; out=; for c in a - b c; do case $c in [a\"-\"c]) out+=1;; *) out+=0;; esac; done; \
                   for c in a '!' b; do case $c in [\"!\"a]) out+=1;; *) out+=0;; esac; done; \
                   case b in \"@(a|b)\") out+=1;; *) out+=0;; esac; [[ b == \"+(b)\" ]]; out+=$?";
        assert_eq!(var(src, "out"), "110111001");
    }

    #[test]
    fn nested_extglob_groups_stay_fast() {
        let src =
            "shopt -s extglob; x=$(printf 'a%.0s' {1..40}); [[ ${x}b == +(+(a)|+(a|aa))c ]]; s=$?";
        assert_eq!(var(src, "s"), "1");
        // Twenty-four groups deep: a fuzz input like it once took a minute.
        let pattern = format!("{}a{}x", "*(*(**(".repeat(8), ")))".repeat(8));
        let text = "*(**(".repeat(30);
        let start = std::time::Instant::now();
        assert!(!crate::expand::glob_match(&pattern, &text));
        assert!(start.elapsed() < std::time::Duration::from_secs(2));
    }

    /// `#`, `##`, `%` and `%%` once tried a whole match per candidate
    /// length, which took minutes on a fuzz input like this.
    #[test]
    fn extglob_strips_stay_fast() {
        let sh = run(
            "shopt -s extglob; x=$(printf 'a%.0s' {1..200}); p='*(*(*(a)))c'
            a=${x#$p}${x##$p}${x%$p}${x%%$p}; a=${#a}
            y=aabaab; b=${y#*(a)b}.${y##*(a)b}.${y%a*(b)}.${y%%a*(b)}.${y%%!(b)}",
        );
        assert_eq!(sh.env.get("a").as_deref(), Some("800"));
        assert_eq!(sh.env.get("b").as_deref(), Some("aab.aab.aaba.aaba."));
    }
}

mod cd {
    use super::*;

    /// `cd` runs in a `$( )` child: the tests share one working directory.
    #[test]
    fn checks_what_it_is_given() {
        let dir = TempDir::new("cd");
        let d = dir.path().display();
        let src = format!(
            "mkdir {d}/sub; touch {d}/file; cd {d} || exit; \
             a=$(unset PWD; cd sub && echo \"$PWD\"); \
             b=$(cd file/.. 2>/dev/null; echo $?); \
             c=$(unset HOME; cd 2>/dev/null; echo $?); \
             e=$(unset OLDPWD; cd - 2>/dev/null; echo $?)"
        );
        let out = run(&format!("o=$({src}; echo \"$a|$b|$c|$e\")"));
        assert_eq!(out.env.get("o"), Some(format!("{d}/sub|1|1|1")));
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

mod byte_escapes {
    use super::*;

    #[test]
    fn escapes_are_bytes() {
        let sh = run(
            r"a=$(printf '\xc3\xa9'); b=$(printf '%b' '\101\0102\303\251'); c=$(echo -e '\xc3\xa9 \0101 \101'); \
              d=$'\xc3\xa9'; n=${#d}; e=$(printf '\xff' | wc -c); printf -v f '%5b|%.1b' ab cd",
        );
        for (name, want) in [
            ("a", "é"),
            ("b", "ABé"),
            ("c", r"é A \101"),
            ("d", "é"),
            ("n", "1"),
            ("e", "1"),
            ("f", "   ab|c"),
        ] {
            assert_eq!(sh.env.get(name).as_deref(), Some(want), "{name}");
        }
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

mod test_builtin {
    use super::*;

    /// The status of `[ ARGS ]` for each case.
    fn statuses(cases: &[&str]) -> String {
        let mut src = String::new();
        for c in cases {
            let _ = write!(src, "[ {c} ]; out+=$?; ");
        }
        var(&format!("out=; {src}"), "out")
    }

    #[test]
    fn numbers_must_be_numbers() {
        assert_eq!(
            statuses(&[
                "abc -eq 0",
                "99999999999999999999 -eq 0",
                "0x10 -eq 16",
                "'' -eq 0",
                "' 12 ' -eq 12",
                "-5 -lt +3"
            ]),
            "222200"
        );
    }

    #[test]
    fn posix_argument_counts() {
        // One to four arguments: `[ -f = -f ]` compares, `[ ! ]` is a string.
        assert_eq!(
            statuses(&[
                "'('",
                "!",
                "-f = -f",
                "! -z",
                "'(' a ')'",
                "'(' = ')'",
                "! a = b",
                "-n ="
            ]),
            "00010100"
        );
    }

    #[test]
    fn syntax_errors_are_status_2() {
        assert_eq!(
            statuses(&["a b", "1 -eq", "a -a", "x = x -o", "a b c d e", "'(' a"]),
            "222222"
        );
        assert_eq!(var("[ 1 = 1; s=$?", "s"), "2");
    }

    #[test]
    fn expressions() {
        assert_eq!(
            statuses(&[
                "a = a -a b = c",
                "a = a -o b = c",
                "'(' a = b ')' -o '(' 1 -lt 2 ')'",
                "! ! a"
            ]),
            "1000"
        );
    }
}

mod getopts {
    use super::*;

    #[test]
    fn assigning_optind_restarts() {
        let sh = run(
            "getopts ab o -ab; OPTIND=1; getopts ab o -ab; a=$o; getopts a: o -: 2>/dev/null; b=$o; \
             getopts ab 1bad -a 2>/dev/null; c=$?",
        );
        for (name, want) in [("a", "a"), ("b", "?"), ("c", "1")] {
            assert_eq!(sh.env.get(name).as_deref(), Some(want), "{name}");
        }
    }
}

mod traps {
    use super::*;

    #[test]
    fn only_real_signal_numbers() {
        let sh = run(
            "trap 'echo x' -1 2>/dev/null; a=$?; trap 'echo y' 99 2>/dev/null; b=$?; t=$(trap -p)",
        );
        for (name, want) in [("a", "1"), ("b", "1"), ("t", "")] {
            assert_eq!(sh.env.get(name).as_deref(), Some(want), "{name}");
        }
    }

    /// `^C` reaches the script and the command it waits for alike; the
    /// command sends it to both here, as the terminal would.
    #[test]
    fn interrupt_waits_for_the_foreground_command() {
        // Started with `^C` ignored, as `cmd &` starts in a script, the
        // commands cannot catch it either.
        if run("").was_ignored_on_entry(rustix::process::Signal::INT.as_raw()) {
            return;
        }
        let sh = run("both='sleep 0.2; kill -INT $PPID; kill -INT $$'
            a=$(sh -c \"trap 'exit 3' INT; $both\"; echo on $?)
            b=$( (sh -c \"$both\"; echo on); echo $?)
            c=$( (trap 'echo bye' EXIT; sh -c \"$both\"; echo on) )");
        for (name, want) in [("a", "on 3"), ("b", "130"), ("c", "bye")] {
            assert_eq!(sh.env.get(name).as_deref(), Some(want), "{name}");
        }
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
        assert_eq!(sh.env.get("f").as_deref(), Some("hBET"));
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

mod posix {
    use super::*;

    #[test]
    fn special_builtin_failures_end_the_shell() {
        for cmd in [
            "readonly q=1; export q=2",
            "readonly 1a=2",
            "exec 9</nope",
            "eval if",
            "set -Z",
            ": </nope",
        ] {
            let src = format!(
                "a=$({cmd}; echo on) 2>/dev/null\nb=$(set -o posix; {cmd}; echo on) 2>/dev/null"
            );
            let sh = run(&src);
            assert_eq!(sh.env.get("a").as_deref(), Some("on"), "{cmd}");
            assert_eq!(sh.env.get("b").as_deref(), Some(""), "{cmd}");
        }
        assert_eq!(
            var("x=$(set -o posix; command export 1a=2; echo on)", "x"),
            "on"
        );
    }

    // In `$( )`: whether extended patterns are on is the thread's.
    #[test]
    fn extended_patterns_are_off() {
        let check = "case a in $p) printf e;; *) printf l;; esac";
        let src = format!(
            "p='@(a|b)'; x=$({check}; set -o posix; {check}; set -o posix; set +o posix; {check}; \
             set -o posix; shopt -s extglob; {check}; set +o posix; {check}; \
             shopt -u extglob; set +o posix; {check}; set -o posix; set +o posix; {check})"
        );
        assert_eq!(var(&src, "x"), "eleeell");
        let src = "x=$(shopt -u extglob; p='@(a|b)'; [[ a == $p && a != \"$p\" ]] && echo on)";
        assert_eq!(var(src, "x"), "on");
    }

    #[test]
    fn redirect_targets_and_trap_names() {
        let dir = TempDir::new("posix");
        let at = dir.path().display();
        let src =
            format!("f='{at}/a *'; x=$(set -o posix; echo hi >$f; cat <\"$f\"; trap : TERM; trap)");
        assert_eq!(var(&src, "x"), "hi\ntrap -- ':' TERM");
    }

    #[test]
    fn traps_leave_loops_and_functions() {
        let sh = run(
            "x=$(trap 'return 5' USR1; f() { kill -USR1 $BASHPID; echo no; }; f; echo $?
                 g() { kill -USR1 $BASHPID; }; g; echo $?)
             y=$(trap break USR1; for i in 1 2; do kill -USR1 $BASHPID; echo $i; done; echo $i)
             z=$(trap continue USR1; for i in 1 2; do kill -USR1 $BASHPID; echo no; done; echo $i)",
        );
        for (name, want) in [("x", "5\n5"), ("y", "1"), ("z", "2")] {
            assert_eq!(sh.env.get(name).as_deref(), Some(want), "{name}");
        }
    }

    #[test]
    fn waiting_for_the_parents_child() {
        let src = "sleep 0.1 & p=$!; x=$(wait $p 2>/dev/null; echo $?); wait $p; x+=$?";
        assert_eq!(var(src, "x"), "1270");
    }

    #[test]
    fn variables_that_start_at_their_defaults() {
        for (name, want) in [("IFS", " \t\n"), ("OPTIND", "1"), ("PS4", "+ ")] {
            assert_eq!(var("", name), want, "{name}");
        }
    }

    #[test]
    fn lines_joined_on_standard_input() {
        use crate::stdin_script::ends_in_continuation;
        for src in ["echo a \\\n", "echo 'b\n' \\\n", "\\\n", "a | \\\\\\\n"] {
            assert!(ends_in_continuation(src), "{src:?}");
        }
        for src in ["echo a\n", "echo a\\\\\n", "echo a # b \\\n", "echo a \\"] {
            assert!(!ends_in_continuation(src), "{src:?}");
        }
    }

    #[test]
    fn statuses() {
        let sh = run("eval if; a=$?; ''; b=$?; source() { c=mine; }; source");
        for (name, want) in [("a", "2"), ("b", "127"), ("c", "mine")] {
            assert_eq!(sh.env.get(name).as_deref(), Some(want), "{name}");
        }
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
    fn a_child_exits_with_the_return_status() {
        let sh = run(
            "f() { (return 3); a=$?; x=$(return 4); b=$?; return 5 | cat; c=${PIPESTATUS[0]}; }; f",
        );
        for (name, want) in [("a", "3"), ("b", "4"), ("c", "5")] {
            assert_eq!(sh.env.get(name).as_deref(), Some(want), "{name}");
        }
    }

    #[test]
    fn an_and_or_list_passes_on_each_status() {
        for (src, want) in [
            ("(exit 3) || out=$?", "3"),
            ("false; (exit 3) || out=$?", "3"),
            ("[[ a == b ]] || out=$?", "1"),
            ("(( 0 )) || out=$?", "1"),
            ("false | (exit 6) || out=$?", "6"),
            ("! (exit 0) || out=$?", "1"),
            ("false; (true) && out=$?", "0"),
            ("(exit 4) || (exit 5) || out=$?", "5"),
        ] {
            assert_eq!(var(src, "out"), want, "{src}");
        }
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
    fn source_searches_path_first() {
        let dir = TempDir::new("source");
        let at = dir.path().display().to_string();
        let src = format!(
            "mkdir {at}/p {at}/q {at}/q/n; echo 'echo path' >{at}/p/n; echo 'echo here' >{at}/n\n\
             a=$(cd {at}; PATH={at}/q:{at}/p; . n); b=$(cd {at}; PATH={at}/q; . n)\n\
             c=$(cd {at}; set -o posix; PATH={at}/q; . n 2>&1; echo no)"
        );
        let sh = run(&src);
        assert_eq!(sh.env.get("a").as_deref(), Some("path"));
        assert_eq!(sh.env.get("b").as_deref(), Some("here"));
        assert!(
            sh.env
                .get("c")
                .is_some_and(|c| c.contains("n: file not found"))
        );
    }

    #[test]
    fn return_ends_a_startup_file() {
        let dir = TempDir::new("startup");
        let file = dir.path().join("profile");
        // A byte that is not UTF-8, as in an old locale's comment.
        assert!(std::fs::write(&file, b"# \xe9\nfrom=$BASH_SOURCE\nreturn 0\nfrom=no\n").is_ok());
        let _lock = one_at_a_time();
        let mut shell = Shell::new(Env::from_process(), false);
        crate::startup::source_if_exists(&mut shell, &file);
        crate::startup::source_if_exists(&mut shell, &dir.path().join("missing"));
        assert_eq!(shell.env.get("from").as_deref(), file.to_str());
        assert_eq!(shell.sourcing, 0);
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
    fn pipeline_stage_expands_before_redirecting() {
        let dir = TempDir::new("stageorder");
        let f = dir.path().join("f");
        let src = format!(
            "echo hello > {f}; echo $(cat {f}) > {f} | cat; read v < {f}",
            f = f.display()
        );
        assert_eq!(var(&src, "v"), "hello");
    }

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

mod numbered_input {
    use super::*;

    #[test]
    fn here_documents_and_strings_on_other_descriptors() {
        let sh = run(
            "a=$(cat 4<<<hi <&4); b=$(cat 5<<EOF <&5\ndoc\nEOF\n); c=$({ read -u 6 c; echo $c; } 6<<<six); read d <<< zero",
        );
        for (name, want) in [("a", "hi"), ("b", "doc"), ("c", "six"), ("d", "zero")] {
            assert_eq!(sh.env.get(name).as_deref(), Some(want), "{name}");
        }
    }

    #[test]
    fn delimiters_as_bash_reads_them() {
        let src = "x=1; a=$(cat <<\"E\\\"F\"\n$x\nE\"F\n); b=$(cat <<EO\\\nF\n$x\nEOF\n); c=after";
        let sh = run(src);
        for (name, want) in [("a", "$x"), ("b", "1"), ("c", "after")] {
            assert_eq!(sh.env.get(name).as_deref(), Some(want), "{name}");
        }
    }

    #[test]
    fn descriptor_variables_for_here_documents() {
        let sh = run("exec {h}<<<hello; read -u $h a; exec {d}<<EOF\ndoc $a\nEOF\nread -u $d b");
        assert_eq!(sh.env.get("b").as_deref(), Some("doc hello"));
    }

    #[test]
    fn exec_keeps_a_process_substitution() {
        assert_eq!(
            var(
                "y=$(exec 3< <(echo fd3); read -u 3 y; exec 3<&-; echo $y)",
                "y"
            ),
            "fd3"
        );
    }
}

mod command_lookup {
    use super::*;

    #[test]
    fn command_v_and_type_as_in_bash() {
        let dir = TempDir::new("cmdv");
        let d = dir.path().display();
        let src = format!(
            "mkdir {d}/sub; a=$(command -v /bin/sh); command -v {d}/sub; b=$?; c=$(command -v if); \
             t=$(type -t while); printf '#!/bin/sh\\n' > {d}/lx; chmod +x {d}/lx; e=$(cd {d} && PATH=\":$PATH\" command -v lx)"
        );
        let sh = run(&src);
        for (name, want) in [
            ("a", "/bin/sh"),
            ("b", "1"),
            ("c", "if"),
            ("t", "keyword"),
            ("e", "./lx"),
        ] {
            assert_eq!(sh.env.get(name).as_deref(), Some(want), "{name}");
        }
    }

    #[test]
    fn aliases_are_reported_first() {
        let sh = run(
            "alias true='echo t' ll='ls -l'; a=$(type ll); b=$(type -t ll); c=$(command -v ll); \
             d=$(command -V ll); e=$(type -a true | head -2); f=$(type -p ll; echo $?)",
        );
        for (name, want) in [
            ("a", "ll is aliased to `ls -l'"),
            ("b", "alias"),
            ("c", "alias ll='ls -l'"),
            ("d", "ll is aliased to `ls -l'"),
            ("e", "true is aliased to `echo t'\ntrue is a shell builtin"),
            ("f", "0"),
        ] {
            assert_eq!(sh.env.get(name).as_deref(), Some(want), "{name}");
        }
    }

    #[test]
    fn prefix_path_bypasses_the_hash() {
        let dir = TempDir::new("prefixpath");
        let d = dir.path().display();
        let src = format!(
            "ls >/dev/null; PATH=/nonexistent ls 2>/dev/null; gone=$?; \
             printf '#!/bin/sh\\necho mine\\n' > {d}/ls; chmod +x {d}/ls; mine=$(PATH={d} ls)"
        );
        let sh = run(&src);
        assert_eq!(sh.env.get("gone").as_deref(), Some("127"));
        assert_eq!(sh.env.get("mine").as_deref(), Some("mine"));
    }
}

mod prefix_assignments {
    use super::*;

    #[test]
    fn exported_to_what_a_function_or_builtin_runs() {
        let sh = run(
            "f() { sh -c 'echo $B'; }; B=1; a=$(B=2 f); b=$(B=3 eval 'sh -c \"echo \\$B\"'); c=$(sh -c 'echo \"[$B]\"'); \
             Y=2 :; Z=3 export Z; z=$(sh -c 'echo $Z')",
        );
        for (name, want) in [("a", "2"), ("b", "3"), ("c", "[]"), ("B", "1"), ("z", "3")] {
            assert_eq!(sh.env.get(name).as_deref(), Some(want), "{name}");
        }
        assert!(!sh.env.is_exported("B"));
        assert_eq!(sh.env.get("Y"), None);
    }

    #[test]
    fn special_builtins_keep_them_only_in_posix_mode() {
        assert_eq!(var("Y=2 :", "Y"), "");
        assert_eq!(var("set -o posix; Y=2 :", "Y"), "2");
    }
}

mod failures {
    use super::*;

    #[test]
    fn statuses_as_in_bash() {
        let dir = TempDir::new("fail");
        let d = dir.path().display();
        let src = format!(
            "printf x > {d}/nox; mkdir {d}/dir; a=$( (exec {d}/nox) 2>/dev/null; echo $?); \
             b=$( {d}/dir 2>/dev/null; echo $?); c=$( (exec nosuch_zz) 2>/dev/null; echo $?); \
             set -C; echo one > {d}/f; echo two &> {d}/f 2>/dev/null; e=$?; set +C; read f < {d}/f; \
             g=$(set -m; sh -c 'kill -STOP $$'; echo $?; kill -9 %1)"
        );
        let sh = run(&src);
        for (name, want) in [
            ("a", "126"),
            ("b", "126"),
            ("c", "127"),
            ("e", "1"),
            ("f", "one"),
            ("g", "147"),
        ] {
            assert_eq!(sh.env.get(name).as_deref(), Some(want), "{name}");
        }
    }
}

mod bash_details {
    use super::*;

    #[test]
    fn expansions() {
        let sh = run(
            "a=$(cd /; cd /tmp; echo ~+ ~-); unset RANDOM; RANDOM=5; b=$RANDOM; \
             x=hello; c=$(echo \"${x: -1:-5}\" 2>/dev/null) c=$?; d=$((2**4294967296)); \
             declare -A n=([b c]=2); e=${n[b c]}; f() { g=$#; }; set -- ''; f \"${@:+y}\"; \
             set --; f \"${@:+y}\"; h=$g; set -- ''; f \"${@:+y}\"",
        );
        all(
            &sh,
            &[
                ("a", "/tmp /"),
                ("b", "5"),
                ("c", "1"),
                ("d", "0"),
                ("e", "2"),
                ("h", "0"),
                ("g", "1"),
            ],
        );
        let (sh, _) = run_status("declare -A m; m['']=1; i=$?");
        assert_eq!(sh.env.get("i"), None);
    }

    #[test]
    fn no_color_for_dumb_terminals() {
        assert!(crate::paint::refused(&run("TERM=dumb").env));
        assert!(crate::paint::refused(&run("TERM=xterm NO_COLOR=1").env));
        assert!(!crate::paint::refused(
            &run("TERM=xterm; unset NO_COLOR").env
        ));
    }

    #[test]
    fn printf_and_umask() {
        let sh = run(
            "printf % 2>/dev/null; a=$?; b=$(printf 'x%5%y' 2>/dev/null); \
             c=$(umask 077; umask -S 022; umask); \
             d=$(export TZ=UTC; printf '%(%Y)T' 99999999999999999)",
        );
        all(
            &sh,
            &[
                ("a", "1"),
                ("b", "x"),
                ("c", "u=rwx,g=rx,o=rx\n0022"),
                ("d", "1970"),
            ],
        );
    }

    #[test]
    fn builtin_options() {
        let sh = run(
            "a=$(ulimit -Sn hard; echo $?); alias x1=y; b=$(alias -p); alias =x 2>/dev/null; c=$?; \
             alias 'p/q=r' 2>/dev/null; d=$?; e=$(type -P cd; echo $?)$(type -P sh); \
             f=$(cd /tmp; cd /; pushd - >/dev/null; pwd); false & p=$!; wait $p; wait $p; g=$?; \
             fn1() { echo from-child; }; export -f fn1; h=$(env | grep -c '^BASH_FUNC_fn1%%=() {'); \
             export -nf fn1; i=$(env | grep -c BASH_FUNC_fn1)",
        );
        let e = sh.env.get("e").unwrap_or_default();
        assert!(e.starts_with('1') && e.ends_with("/sh"), "{e}");
        all(
            &sh,
            &[
                ("a", "0"),
                ("b", "alias x1='y'"),
                ("c", "1"),
                ("d", "1"),
                ("f", "/tmp"),
                ("g", "1"),
                ("h", "1"),
                ("i", "0"),
            ],
        );
    }

    #[test]
    fn here_documents_of_any_size() {
        let big = "x".repeat(3_000_000);
        let src = format!(
            "a=$(cat <<EOF | wc -c\n{}\nEOF\n)\nb=$(cat <<EOF | wc -c\n{big}\nEOF\n)",
            &big[..69_999]
        );
        let sh = run(&src);
        all(&sh, &[("a", "70000"), ("b", "3000001")]);
    }

    #[test]
    fn term_with_an_exit_trap_does_not_wait_for_a_substitution() {
        // The shell's own clock: one out here would count the wait for the lock.
        let sh = run(
            "SECONDS=0; out=$( (trap 'echo bye' EXIT; x=$(sleep 10); echo after) & sleep 0.3; \
             kill -TERM $!; wait $!; echo $?); quick=$((SECONDS < 8))",
        );
        all(&sh, &[("out", "bye\n143"), ("quick", "1")]);
    }

    #[test]
    fn a_stopped_pipeline_keeps_its_finished_stages() {
        let sh =
            run("w=$(set -m; true | sh -c 'kill -STOP $$'; kill %1; wait %1; echo $?) 2>/dev/null");
        all(&sh, &[("w", "143")]);
    }

    #[test]
    fn a_job_that_stops_again_is_still_there() {
        let sh = run(
            "w=$(set -m; sh -c 'kill -STOP $$; kill -STOP $$; exit 7'; a=$?; fg; b=$?; fg; \
             echo $a $b $?) 2>/dev/null",
        );
        all(&sh, &[("w", "147 147 7")]);
    }

    #[test]
    fn fg_waits_for_all_of_a_pipeline() {
        let sh = run(
            "w=$(set -m; sh -c 'kill -STOP $$' | sh -c 'kill -STOP $$; sleep 0.2; exit 5'; fg; \
             echo $?) 2>/dev/null",
        );
        all(&sh, &[("w", "5")]);
    }

    #[test]
    fn killing_a_stopped_job_continues_it() {
        let sh = run("sleep 30 & kill -STOP $!; sleep 0.2; kill %1; wait $!; a=$?");
        all(&sh, &[("a", "143")]);
    }

    #[test]
    fn empty_pattern_matches() {
        let sh = run(
            "shopt -s extglob\nx=abc; y=; a=${x//*(z)/-}; b=${x//?(b)/-}; c=${y/*/R}; d=${x/@()/-}; \
             e=\"${x//$'b'/B}\"; nl=$'1\\n2'; f=${nl//$'\\n'/+}",
        );
        all(
            &sh,
            &[
                ("a", "-a-b-c"),
                ("b", "-a--c"),
                ("c", "R"),
                ("d", "-abc"),
                ("e", "aBc"),
                ("f", "1+2"),
            ],
        );
    }

    #[test]
    fn printf_options() {
        let sh = run(
            "printf -vA %s hi; printf -v B -- -%s x; printf 2>/dev/null; c=$?; printf -x 2>/dev/null; d=$?; \
             printf -v 2>/dev/null; e=$?",
        );
        all(
            &sh,
            &[("A", "hi"), ("B", "-x"), ("c", "2"), ("d", "2"), ("e", "2")],
        );
    }

    #[test]
    fn counting_an_unset_array_under_nounset() {
        let sh =
            run("a=$(set -u; echo ${#nope[@]}; echo no) b=$?; c=$(set -u; x=(); echo ${#x[@]})");
        all(&sh, &[("a", ""), ("b", "1"), ("c", "0")]);
    }

    #[test]
    fn help_status_and_shopt_options() {
        let sh = run("cd --help >/dev/null; a=$?; printf --help >/dev/null; b=$?");
        all(&sh, &[("a", "2"), ("b", "2")]);
        let args = ["-eO", "extglob", "+O", "dotglob", "-c", "x"].map(str::to_owned);
        let (_, set) = crate::cli::split_set_options(args);
        assert_eq!(set, ["-e", "-O", "extglob", "+O", "dotglob"]);
    }

    #[test]
    fn wait_outlasts_a_stop() {
        let sh = run("sleep 0.5 & p=$!; kill -STOP $p; (sleep 0.3; kill -CONT $p) & wait $p; a=$?");
        all(&sh, &[("a", "0")]);
    }

    #[test]
    fn negative_descriptors_are_errors() {
        let sh = run(
            "x=-1; { echo hi >&$x; } 2>/dev/null; a=$?; v=-1; { : {v}>&-; } 2>/dev/null; b=$?; \
             { exec {w}>&$x; } 2>/dev/null; c=$?",
        );
        all(&sh, &[("a", "1"), ("b", "1"), ("c", "1")]);
    }

    #[test]
    fn read_timeouts_and_counts() {
        let sh = run(
            "{ read -t 1e20 x; a=$?; read -t -1 x; b=$?; } </dev/null 2>/dev/null; \
             read -t 99999999999999999 c </dev/null; c=$?; \
             read -N 3 d e <<< 'a\\bc'; read -n 3 f <<< 'a\\bcd'; \
             read -N 4 g <<< $'ab\\\ncd'; p=$(echo z | read -p PROMPT q 2>&1)",
        );
        all(
            &sh,
            &[
                ("a", "1"),
                ("b", "1"),
                ("c", "1"),
                ("d", "abc"),
                ("e", ""),
                ("f", "abc"),
                ("g", "abcd"),
                ("p", ""),
            ],
        );
    }

    #[test]
    fn waiting_for_pipeline_stages() {
        let mut long = String::from("s=$(echo ok");
        for _ in 0..300 {
            long.push_str(" | cat");
        }
        long.push(')');
        let sh = run(&format!(
            "true | true | true | (sleep 0.3; exit 7) & wait $!; a=$?; {long}; \
             {{ wait -- -1; b=$?; wait %9; c=$?; }} 2>/dev/null"
        ));
        all(&sh, &[("a", "7"), ("s", "ok"), ("b", "1"), ("c", "127")]);
    }

    #[test]
    fn replacement_and_substring_details() {
        let sh = run(
            "x=abc; a=\"${x/b/\"don't\"}\"; y=\"it's\"; b=\"${y//\"'\"/\"'\\\\''\"}\"; \
             unset z; c=\"[${z:0:-1}]\"",
        );
        all(&sh, &[("a", "adon'tc"), ("b", "it'\\''s"), ("c", "[]")]);
    }

    /// Inside `"..."` in a replacement, a backslash escapes only what it
    /// escapes in double quotes, and stays before anything else.
    #[test]
    fn backslashes_in_a_quoted_replacement() {
        let sh = run(r#"y=abc; a="${y/b/"\""}"; b=${y/b/"\x"}; c="${y/b/"a\"b"}"
            d="${y/b/"\\"}"; e="${y/b/"\$"}"; f="${y/b/"x&\"&"}""#);
        all(
            &sh,
            &[
                ("a", "a\"c"),
                ("b", "a\\xc"),
                ("c", "aa\"bc"),
                ("d", "a\\c"),
                ("e", "a$c"),
                ("f", "ax&\"&c"),
            ],
        );
    }

    #[test]
    fn hashall_and_braceexpand_options() {
        let sh = run("set +h +B\na={x,y}; f=$-; set -hB\nb={x,y}; g=$-");
        all(
            &sh,
            &[("a", "{x,y}"), ("b", "{x,y}"), ("f", ""), ("g", "hB")],
        );
        let sh = run("set +B\nset -B\nc=$(echo {p,q})");
        all(&sh, &[("c", "p q")]);
        // Applied when a command runs, not when it is read.
        let sh = run("f() { echo {x,y}; }; set +B; d=$(echo {p,q}; f); set -B; e=$(f)");
        all(&sh, &[("d", "{p,q}\n{x,y}"), ("e", "x y")]);
    }

    #[test]
    fn subshells_list_their_parents_traps() {
        let sh = run(
            "trap 'echo bye' EXIT; s=$(trap); t=$(trap 'echo x' USR1; trap); n=$( (trap) & wait); \
             trap - EXIT",
        );
        all(
            &sh,
            &[
                ("s", "trap -- 'echo bye' EXIT"),
                ("t", "trap -- 'echo x' SIGUSR1"),
                ("n", "trap -- 'echo bye' EXIT"),
            ],
        );
    }

    #[test]
    fn cd_falls_back_to_the_physical_path_and_pwd_checks_pwd() {
        let dir = TempDir::new("cd-physical");
        let d = dir.path().display();
        let sh = run(&format!(
            "a=$(mkdir -p {d}/r/a {d}/r/sub; ln -s {d}/r/a {d}/sl; cd {d}/sl/../sub && pwd -P); \
             b=$(cd /tmp; PWD=/usr; pwd)"
        ));
        all(&sh, &[("a", &format!("{d}/r/sub")), ("b", "/tmp")]);
    }

    #[test]
    fn more_builtin_options() {
        let sh = run(
            "a=$(command -v cd nope true; echo $?); b=$(umask 022; umask -p; umask -p -S); \
             c=$(pushd -n /tmp >/dev/null; pushd -n /usr >/dev/null; dirs +1; dirs -0; popd -n >/dev/null; dirs -p | wc -l); \
             d=$(PATH=/nowhere; command -p -v sh; echo $PATH)",
        );
        // `command -p` searches the C library's standard path, as bash does.
        let sh_dir = crate::sys::standard_path()
            .split(':')
            .find(|dir| Path::new(dir).join("sh").exists())
            .map(str::to_owned);
        assert_eq!(
            sh.env.get("d"),
            sh_dir.map(|dir| format!("{dir}/sh\n/nowhere"))
        );
        all(
            &sh,
            &[
                ("a", "cd\ntrue\n0"),
                ("b", "umask 0022\numask -S u=rwx,g=rx,o=rx"),
                ("c", "/usr\n/tmp\n2"),
            ],
        );
    }

    #[test]
    fn replacement_and_pattern_details() {
        let sh = run(
            "shopt -s extglob; x='a b'; a=\"${x// /$'\\n'}\"; e=; b=\"[${e//?(a)/X}${e//*(a)/S}${e/%?(a)/E}]\"; \
             y='a[b'; c=\"${y//[/X}\"; w=a.b; d=\"${w/./\\.}\"; z='a*b'; f=\"${z//'*'/X}\"; \
             g=$(printf %s $'\\c?' | od -An -tx1); set -- p q; IFS=:; h=$(cat <<EOF\n$*\nEOF\n); unset IFS",
        );
        all(
            &sh,
            &[
                ("a", "a\nb"),
                ("b", "[SE]"),
                ("c", "aXb"),
                ("d", "a.b"),
                ("f", "aXb"),
                ("g", " 7f"),
                ("h", "p q"),
            ],
        );
    }

    #[test]
    fn a_reference_to_its_own_name_is_the_outer_variable() {
        let sh =
            run("f() { local -n arr=$1; arr=(x y); }; arr=(1); f arr 2>/dev/null; a=\"${arr[*]}\"");
        all(&sh, &[("a", "x y")]);
    }

    #[test]
    fn heredoc_bodies_after_a_rewind() {
        let sh = run("s=$(cat <<A; [[ b ]] && cat <<B\none\nA\ntwo\nB\n)");
        all(&sh, &[("s", "one\ntwo")]);
    }

    #[test]
    fn nul_bytes_as_in_bash() {
        let sh = run(
            "a=$(printf 'a\\0b' 2>/dev/null); a=${#a}; b=$(printf 'c\\0d\\n' | { read -r y; echo ${#y}; }); \
             printf -v z 'e\\0f'; c=${#z}; d=$(printf 'g\\0h\\0' | { mapfile -t m; echo ${#m[0]}; })",
        );
        all(&sh, &[("a", "2"), ("b", "2"), ("c", "1"), ("d", "1")]);
    }

    #[test]
    fn patterns_search_in_linear_time() {
        let sh = run(
            "SECONDS=0; shopt -s extglob; x=$(printf '%.0sxya' {1..8000}); a=${x//a*b/}; a=${#a}; \
             y=$(printf '%.0sbc' {1..1000}); b=${y//+(b)/c}; b=${#b}; \
             quick=$((SECONDS < 5))",
        );
        // Quadratic, it took several seconds even optimized.
        all(&sh, &[("a", "24000"), ("b", "2000"), ("quick", "1")]);
    }

    #[test]
    fn saved_descriptors_survive_redirects_of_their_number() {
        let dir = TempDir::new("saved-fds");
        let d = dir.path().display();
        let sh = run(&format!(
            "a=$(echo x >/dev/null 10>{d}/f; echo visible); b=$({{ {{ exec 10>/dev/null; }} 2>/dev/null; echo e >&2; }} 2>&1); \
             c=$(echo both &>>{d}/g; echo again &>>{d}/g; cat {d}/g)"
        ));
        all(&sh, &[("a", "visible"), ("b", "e"), ("c", "both\nagain")]);
    }

    #[test]
    fn errtrace_reaches_subshells() {
        let sh = run("n=$(set -E; trap 'echo e' ERR; (false); true); n=$(echo \"$n\" | wc -l)");
        all(&sh, &[("n", "2")]);
    }

    #[test]
    fn errors_drop_only_their_command() {
        let sh = run(
            "readonly r=1; r=2; a=same\nb=next\nf() { x=$((1/0)); }; f; c=same\nd=next\n\
             shift 5; e=goes-on\nunset r; g=goes-on\neval 'if'; h=goes-on",
        );
        assert_eq!(sh.env.get("a"), None);
        assert_eq!(sh.env.get("c"), None);
        all(
            &sh,
            &[
                ("b", "next"),
                ("d", "next"),
                ("e", "goes-on"),
                ("g", "goes-on"),
                ("h", "goes-on"),
            ],
        );
        let sh = run("i=$(set -o posix; shift 5; echo no) j=$?");
        all(&sh, &[("i", ""), ("j", "1")]);
    }
}

mod scripts_without_shebang {
    use super::*;

    #[test]
    fn run_by_the_shell() {
        let dir = TempDir::new("noshebang");
        let d = dir.path().display();
        let src = format!(
            "printf 'echo \"$1|$#\"; exit 7\\n' > {d}/s; chmod +x {d}/s; out=$({d}/s 'a b' c); st=$?; \
             printf '\\177ELF\\0x' > {d}/b; chmod +x {d}/b; {d}/b 2>/dev/null; bin=$?"
        );
        let sh = run(&src);
        for (name, want) in [("out", "a b|2"), ("st", "7"), ("bin", "126")] {
            assert_eq!(sh.env.get(name).as_deref(), Some(want), "{name}");
        }
    }
}

mod children {
    use super::*;

    /// `set -m` in a `$( )` child: in the test process itself it would
    /// change signal dispositions under the other tests.
    #[test]
    fn kill_a_group_and_go_on_past_errors() {
        let src = "out=$(set -m; sleep 5 & p=$!; kill -- -$p; a=$?; wait $p; b=$?; \
                   sleep 5 & q=$!; kill 999999 $q 2>/dev/null; c=$?; wait $q; d=$?; \
                   kill 999999 2>/dev/null; echo \"$a $b $c $d $?\")";
        assert_eq!(var(src, "out"), "0 143 0 143 1");
    }

    #[test]
    fn background_commands_without_job_control() {
        let dir = TempDir::new("bgstdin");
        let f = dir.path().join("f");
        let src = format!(
            "echo data > {f}; a=$(cat & wait); b=$(cat < {f} & wait); c=$(echo piped | {{ cat & wait; }}); \
             ign=$(grep SigIgn /proc/self/status & wait); \
             trap : EXIT; trapped=$(grep SigIgn /proc/self/status & wait); trap - EXIT",
            f = f.display()
        );
        let sh = run(&src);
        for (name, want) in [("a", ""), ("b", "data"), ("c", "piped")] {
            assert_eq!(sh.env.get(name).as_deref(), Some(want), "{name}");
        }
        // SIGINT and SIGQUIT are bits 2 and 3; the test runner may ignore more.
        for name in ["ign", "trapped"] {
            let mask = sh.env.get(name).and_then(|line| {
                u64::from_str_radix(line.trim_start_matches("SigIgn:").trim(), 16).ok()
            });
            assert_eq!(mask.map(|m| m & 0b110), Some(0b110), "{name}");
        }
    }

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

mod config_file {
    use super::*;

    #[test]
    fn bad_values_keep_only_their_default() {
        let dir = TempDir::new("config");
        let config_dir = dir.path().join("swagsh");
        assert!(std::fs::create_dir(&config_dir).is_ok());
        let text = "[prompt]\ndirectory_color = \"no-such-color\"\n[prompt.git]\n\
                    show = \"status\"\n[history]\nsize = [\n  1,\n  2,\n]\nignore_dups = false\nbogus = 1\n\
                    [nope]\nx = 1\n[completion]\nnever_ask = [\"mytool\", 3]\nhelp = \"no\"\n";
        assert!(std::fs::write(config_dir.join("config.toml"), text).is_ok());
        let sh = run(&format!("XDG_CONFIG_HOME={}", dir.path().display()));
        let (config, note) = crate::repl::config::load(&sh.env);
        assert_eq!(config.prompt.git.show, crate::repl::config::GitShow::Status);
        assert!(!config.history.ignore_dups);
        // What lets Tab run programs fails closed.
        assert_eq!(config.completion.never_ask, ["mytool"]);
        assert!(!config.completion.help);
        let defaults = crate::repl::config::Config::default();
        assert_eq!(config.history.size, defaults.history.size);
        assert_eq!(
            config.prompt.directory_color,
            defaults.prompt.directory_color
        );
        let note = note.unwrap_or_default();
        for problem in [
            "history.size",
            "history.bogus",
            "nope",
            "prompt.directory_color",
        ] {
            assert!(note.contains(problem), "{problem} not in {note}");
        }
    }

    #[test]
    fn startup_section_and_template() {
        use crate::repl::config::{Banner, TEMPLATE, load};
        let dir = TempDir::new("config-startup");
        let config_dir = dir.path().join("swagsh");
        assert!(std::fs::create_dir(&config_dir).is_ok());
        let file = config_dir.join("config.toml");
        let sh = run(&format!("XDG_CONFIG_HOME={}", dir.path().display()));
        assert!(std::fs::write(&file, TEMPLATE).is_ok());
        let (config, note) = load(&sh.env);
        assert_eq!(note, None);
        assert_eq!(config.startup.banner, Banner::Tip);
        assert_eq!(config.startup.run, Vec::<String>::new());
        let text =
            "[startup]\nbanner = \"none\"\nrun = [\"fastfetch\", 3]\n[banner]\ntips = true\n";
        assert!(std::fs::write(&file, text).is_ok());
        let (config, note) = load(&sh.env);
        assert_eq!(config.startup.banner, Banner::None);
        assert_eq!(config.startup.run, ["fastfetch"]);
        let note = note.unwrap_or_default();
        assert!(
            note.contains("startup.run") && note.contains("banner"),
            "{note}"
        );
    }

    #[test]
    fn startup_commands_run_in_order_past_a_failure() {
        let _lock = one_at_a_time();
        let mut sh = Shell::new(Env::from_process(), false);
        assert!(sh.run_source("g() { out+=\"[$1]\"; }", "test").is_ok());
        let commands = ["g a", "nope_cmd_xyz 2>/dev/null", "g 'b c'", "false"].map(String::from);
        crate::repl::run_startup(&mut sh, &commands);
        assert_eq!(sh.env.get("out").as_deref(), Some("[a][b c]"));
        assert_eq!(sh.last_status.0, 1);
        sh.noexec = true;
        crate::repl::run_startup(&mut sh, &commands);
        assert_eq!(sh.env.get("out").as_deref(), Some("[a][b c]"));
    }

    #[test]
    fn a_line_that_is_not_toml_is_left_out() {
        let dir = TempDir::new("config-syntax");
        let config_dir = dir.path().join("swagsh");
        assert!(std::fs::create_dir(&config_dir).is_ok());
        let text = "[history]\nignore_dups = false\nthis is not toml\nsize = 7\n";
        assert!(std::fs::write(config_dir.join("config.toml"), text).is_ok());
        let sh = run(&format!("XDG_CONFIG_HOME={}", dir.path().display()));
        let (config, note) = crate::repl::config::load(&sh.env);
        assert!(!config.history.ignore_dups);
        assert_eq!(config.history.size, 7);
        assert!(note.is_some_and(|n| n.contains("line 3")));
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
    fn branch_has_no_control_characters() {
        let dir = TempDir::new("git-esc");
        let git_dir = dir.path().join(".git");
        assert!(std::fs::create_dir(&git_dir).is_ok());
        assert!(std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/a\x1b]0;x\x07b\n").is_ok());
        let info = git::info(dir.path(), false, &Env::from_process());
        assert_eq!(info.map(|i| i.branch), Some("a]0;xb".to_owned()));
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

mod prompt_width {
    use crate::repl::split_prompt;

    #[test]
    fn marked_sequences_are_shown_but_not_measured() {
        let (measured, shown) =
            split_prompt("\x01\x1b]0;t\x07\x02\x01\x1b[32m\x02P> \x01\x1b[0m\x02");
        assert_eq!(measured, "P> ");
        assert_eq!(shown, "\x1b]0;t\x07\x1b[32mP> \x1b[0m");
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
    fn quoting_and_patterns_as_in_bash() {
        assert_eq!(expanded("echo \"done!\""), None);
        assert_eq!(expanded("ls [!a]* !(x)"), None);
        assert_eq!(expanded("echo '!!'"), None);
        // A `'` inside double quotes quotes nothing.
        assert_eq!(
            expanded("echo \"it's\" !!").as_deref(),
            Some("echo \"it's\" ls -l /tmp")
        );
        assert_eq!(
            expanded("echo \"a!!\"").as_deref(),
            Some("echo \"als -l /tmp\"")
        );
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
        assert_eq!(option_words("-v, --verbose..."), ["-v", "--verbose"]);
        assert_eq!(option_words("--color[=WHEN]"), ["--color"]);
        assert_eq!(option_words("--format=FORMAT, -f"), ["--format", "-f"]);
        assert_eq!(option_words("- (a dash)"), Vec::<String>::new());
    }

    #[test]
    fn slow_whatis_is_given_up() {
        use std::os::unix::fs::PermissionsExt as _;
        let _lock = super::one_at_a_time();
        let dir = super::TempDir::new("whatis");
        let bin = dir.path().join("bin");
        let man1 = dir.path().join("share/man/man1");
        assert!(std::fs::create_dir_all(&bin).is_ok() && std::fs::create_dir_all(&man1).is_ok());
        assert!(std::fs::write(man1.join("tool-sub.1"), "").is_ok());
        let whatis = bin.join("whatis");
        assert!(std::fs::write(&whatis, "#!/bin/sh\nexec sleep 30\n").is_ok());
        assert!(std::fs::set_permissions(&whatis, std::fs::Permissions::from_mode(0o755)).is_ok());
        let start = std::time::Instant::now();
        let path = bin.display().to_string();
        let found = crate::repl::manpage::subcommands("tool", &path, None);
        assert_eq!(found, vec![("sub".to_owned(), String::new())]);
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn a_pipe_held_past_the_kill_is_given_up() {
        use std::os::unix::fs::PermissionsExt as _;
        let _lock = super::one_at_a_time();
        if !super::has_program("setsid") {
            return;
        }
        let dir = super::TempDir::new("whatis-setsid");
        let bin = dir.path().join("bin");
        let man1 = dir.path().join("share/man/man1");
        assert!(std::fs::create_dir_all(&bin).is_ok() && std::fs::create_dir_all(&man1).is_ok());
        assert!(std::fs::write(man1.join("tool-sub.1"), "").is_ok());
        let whatis = bin.join("whatis");
        // Out of the group the timeout kills, still holding the pipe.
        let script = "#!/bin/sh\nsetsid sleep 6 &\necho 'tool-sub (1) - It'\n";
        assert!(std::fs::write(&whatis, script).is_ok());
        assert!(std::fs::set_permissions(&whatis, std::fs::Permissions::from_mode(0o755)).is_ok());
        let start = std::time::Instant::now();
        let path = bin.display().to_string();
        let found = crate::repl::manpage::subcommands("tool", &path, None);
        assert_eq!(found, vec![("sub".to_owned(), String::new())]);
        assert!(start.elapsed() < std::time::Duration::from_secs(4));
    }
}

mod usage {
    use crate::repl::usage::parse;

    #[test]
    fn options_and_subcommands_from_help() {
        let clap = "Rust's package manager

Usage: cargo [OPTIONS] [COMMAND]

Options:
  -V, --version                  Print version info and exit
      --list                     List installed commands
  -v, --verbose...               Use verbose output
  -Z <FLAG>                      Unstable flags to Cargo, see 'cargo -Z help' for
                                 details
  -h, --help
          Print help. More on it

Commands:
    build, b    Compile the current package
    check, c    Analyze the current package and report errors, but don't
                build object files
    new
            Create a new cargo package
    ...         See all commands with --list
";
        let help = parse(clap, "cargo");
        let options: Vec<(String, &str)> = help
            .page
            .options
            .iter()
            .map(|o| (o.words.join(" "), o.what.as_str()))
            .collect();
        assert_eq!(
            options,
            [
                ("-V --version".to_owned(), "Print version info and exit"),
                ("--list".to_owned(), "List installed commands"),
                ("-v --verbose".to_owned(), "Use verbose output"),
                (
                    "-Z".to_owned(),
                    "Unstable flags to Cargo, see 'cargo -Z help' for"
                ),
                ("-h --help".to_owned(), "Print help"),
            ]
        );
        let subs: Vec<&str> = help.subcommands.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(subs, ["build", "check", "new"]);
        assert_eq!(help.subcommands[2].1, "Create a new cargo package");
        assert!(help.page.operands);

        let cobra = "Usage:\n  tool [command]\n\nAvailable Commands:\n  serve       Run it\n\nFlags:\n  -h, --help   help for tool\n";
        let help = parse(cobra, "tool");
        assert_eq!(
            help.subcommands,
            [("serve".to_owned(), "Run it".to_owned())]
        );
        assert_eq!(help.page.options.len(), 1);

        let only_options = "Usage: cargo build [OPTIONS]\n\nOptions:\n  -q, --quiet  Quiet\n";
        assert!(!parse(only_options, "cargo-build").page.operands);
        // A heading whose sixth byte is inside a character.
        assert_eq!(parse("aaaaaé:\n  -x  X\n", "t").page.options.len(), 1);
    }

    #[test]
    fn programs_run_in_an_empty_private_directory() {
        use std::os::unix::fs::PermissionsExt as _;
        let _lock = super::one_at_a_time();
        let scratch = crate::repl::usage::Scratch::new();
        assert!(scratch.is_some());
        let Some(scratch) = scratch else { return };
        let dir = scratch.path().to_owned();
        let mode = std::fs::metadata(&dir).map(|m| m.permissions().mode() & 0o777);
        assert_eq!(mode.ok(), Some(0o700));
        assert_eq!(std::fs::read_dir(&dir).map(Iterator::count).ok(), Some(0));
        assert!(std::fs::write(dir.join("left"), "").is_ok());
        drop(scratch);
        assert!(!dir.exists());
    }

    #[test]
    fn scripts_are_not_asked() {
        use std::os::unix::fs::PermissionsExt as _;
        let _lock = super::one_at_a_time();
        let dir = super::TempDir::new("usage");
        let tool = dir.path().join("tool");
        let ran = dir.path().join("ran");
        let script = format!(
            "#!/bin/sh\n: > {}\necho 'Commands:'\necho '  sub  It'\n",
            ran.display()
        );
        assert!(std::fs::write(&tool, script).is_ok());
        assert!(std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).is_ok());
        assert!(crate::repl::usage::ask(&tool, "tool", None).is_none());
        assert!(!ran.exists());
    }
}

mod menu {
    use crate::repl::menu::{Rows, cut};

    #[test]
    fn rows_and_cursor() {
        // Color takes no room; the prompt's first line is a row of its own.
        let rows = Rows::of("\x1b[1mdir\x1b[0m\n> abc", 14, 10);
        assert_eq!((rows.total, rows.cursor, rows.wrapped_end), (2, (1, 2), 1));
        // Filled to the last column: the terminal keeps the cursor on that
        // row, the editor moves it to the next.
        let rows = Rows::of("> abcdefgh", 10, 10);
        assert_eq!((rows.total, rows.cursor, rows.wrapped_end), (1, (0, 9), 1));
        let rows = Rows::of("> abcdefghij", 3, 10);
        assert_eq!((rows.total, rows.cursor, rows.wrapped_end), (2, (0, 3), 1));
        assert_eq!(cut("abcdef", 4), "abc…");
        assert_eq!(cut("abc", 4), "abc");
    }
}

mod bytes_not_utf8 {
    use std::os::unix::ffi::OsStrExt as _;

    use super::*;

    #[test]
    fn are_counted_split_and_matched_as_bash_does() {
        let sh = run(r#"hex() { od -An -tx1 | tr -d ' \n'; }
            a=$(printf '\xffabcdef\n' | { read -rn1 c; read -r r; printf '%s|%s' "$c" "$r" | hex; })
            b=$(printf '\xc3abc\n' | { read -rn2 c; printf %s "$c" | hex; })
            d=$(printf 'a\xffb' | { read -rd $'\xff' x; printf %s "$x"; })
            m=$(mapfile -d $'\xff' arr < <(printf 'p\xffq\xf4r'); printf %s "${arr[0]}" | hex)
            x=$'\xc3'; x+=$'\xa9'; n=${#x}
            [[ $'\xff' == [[:print:]] ]] && p=1
            u=$($'nope\xff' 2>/dev/null; echo $?)
            t=$( (set -x; : $'\xff') 2>&1 | hex)"#);
        let values = [
            ("a", "ff7c616263646566"),
            ("b", "c36162"),
            ("d", "a"),
            ("m", "70ff"),
            ("n", "1"),
            ("u", "127"),
            ("t", "2b203a20ff0a"),
        ];
        for (name, want) in values {
            assert_eq!(sh.env.get(name).as_deref(), Some(want), "{name}");
        }
        assert!(sh.env.get("p").is_none());
    }

    #[test]
    fn are_kept_through_variables_files_and_programs() {
        let dir = TempDir::new("bytes");
        let d = dir.path().display();
        let sh = run(&format!(
            r#"x=$'a\xffb'; n=${{#x}}; mid=$(printf %s "${{x:1:1}}" | od -An -tx1)
            s=$(printf 'c\xfed'); sn=${{#s}}
            e=$'\xc3'$'\xa9'; en=${{#e}}; [[ $e == é ]] && eq=1
            printf 'r\xfd\n' | {{ read l; printf %s "$l" > {d}/read.out; }}
            echo "$x" > {d}/$'f\xfc'; for f in {d}/f*; do [ -e "$f" ] && found=${{f##*/}}; done
            mkdir {d}/$'d\xfb' && here=$(cd {d}/$'d\xfb' && pwd | od -An -tx1 | tr -d ' \n')
            q=$(printf %q "$x"); dq=$(declare -p x)
            export V=$'\xfa'; env=$(env | grep -a '^V=' | od -An -tx1 | tr -d ' \n'); unset V"#
        ));
        let values = [
            ("n", "3"),
            ("mid", " ff"),
            ("sn", "3"),
            ("en", "1"),
            ("eq", "1"),
            ("q", "$'a\\377b'"),
            ("dq", "declare -- x=$'a\\377b'"),
            ("env", "563dfa0a"),
        ];
        for (name, want) in values {
            assert_eq!(sh.env.get(name).as_deref(), Some(want), "{name}");
        }
        assert!(sh.env.get("here").is_some_and(|h| h.ends_with("2f64fb0a")));
        assert_eq!(
            std::fs::read(dir.path().join("read.out")).ok(),
            Some(b"r\xfd".to_vec())
        );
        let file = std::ffi::OsStr::from_bytes(b"f\xfc");
        assert_eq!(
            std::fs::read(dir.path().join(file)).ok(),
            Some(b"a\xffb\n".to_vec())
        );
        assert!(
            sh.env
                .get("found")
                .is_some_and(|f| *crate::bytes::encode(&f) == b"f\xfc"[..])
        );
    }
}

mod completion {
    use rustyline::completion::Completer;
    use rustyline::history::DefaultHistory;

    use super::*;

    /// The replacements Tab offers at the end of `line`, and where they go.
    fn complete(sh: &Shell, line: &str) -> (usize, Vec<String>) {
        let helper = crate::repl::helper::ShellHelper::new(&crate::repl::config::Config::default());
        helper.refresh(sh);
        let history = DefaultHistory::new();
        let ctx = rustyline::Context::new(&history);
        let (start, pairs) = helper.complete(line, line.len(), &ctx).unwrap_or_default();
        (start, pairs.into_iter().map(|p| p.replacement).collect())
    }

    #[test]
    fn paths_quoted_escaped_and_after_assignments() {
        let dir = TempDir::new("completion");
        let d = dir.path().display().to_string();
        for f in [
            "my file.txt",
            "it's.txt",
            "dir one/",
            "dir one/inner.rs",
            "plain/",
            "tilde~x",
            "#hash",
        ] {
            let path = dir.path().join(f);
            let made = if f.ends_with('/') {
                std::fs::create_dir_all(&path)
            } else {
                std::fs::write(&path, "")
            };
            assert!(made.is_ok());
        }
        let sh = run(&format!("D={d}; ZQXV_COMPLETION=1"));
        let cases: &[(String, usize, &str)] = &[
            (format!("ls {d}/my"), 3, "/my\\ file.txt "),
            (format!("ls '{d}/it"), 3, "/it'\\''s.txt' "),
            (format!("ls \"{d}/dir one/in"), 3, "/dir one/inner.rs\" "),
            (format!("ls '{d}/dir one'/in"), 3, "'/inner.rs "),
            (format!("ls {d}/ti"), 3, "/tilde~x "),
            (format!("ls {d}/#"), 3, "/#hash "),
            (format!("X={d}/my"), 2, "/my\\ file.txt "),
            (format!("cmd --file={d}/pl"), 11, "/plain/"),
            (format!("P=/usr:{d}/pl"), 7, "/plain/"),
        ];
        for (line, start, end) in cases {
            let (at, found) = complete(&sh, line);
            assert_eq!(at, *start, "{line}");
            assert!(
                matches!(found.as_slice(), [only] if only.ends_with(end)),
                "{line}: {found:?}"
            );
        }
        assert_eq!(complete(&sh, "cd $D/di").1.len(), 1);
        assert!(complete(&sh, "ec").1.contains(&"echo ".to_owned()));
        assert_eq!(complete(&sh, "unset ZQXV_").1, ["ZQXV_COMPLETION"]);
    }
}

/// The shell on a terminal, which takes a real one and a process of its own:
/// `script` makes the terminal, and this program runs again on it, for
/// [`terminal::shell`] alone.
mod terminal {
    use super::*;

    /// What that shell is to run.
    const SCRIPT: &str = "SWAGSH_TEST_SCRIPT";

    /// Not a test but the shell of the others, started by `sh` like any
    /// command in a script. Without a script there is nothing to do.
    #[test]
    fn shell() {
        let Ok(script) = std::env::var(SCRIPT) else {
            return;
        };
        crate::sys::let_children_run_first();
        let mut shell = Shell::new(Env::from_process(), true);
        assert!(shell.run_source(&script, "test").is_ok());
    }

    /// The same in a fork, for what the shell does before it has the terminal.
    /// A test has a thread besides its own, and gets a little further after a
    /// stop than the shell would. A fork has one thread, like the shell.
    #[test]
    fn forked_shell() {
        if std::env::var_os(SCRIPT).is_none() {
            return;
        }
        // SAFETY: the other thread waits for this one, and holds nothing.
        let forked = unsafe { crate::sys::fork() };
        assert!(forked.is_ok(), "cannot fork");
        if let Ok(crate::sys::Fork::ParentOf(child)) = forked {
            let options = rustix::process::WaitOptions::empty();
            assert!(rustix::process::waitpid(Some(child), options).is_ok());
        } else {
            shell();
            std::process::exit(0);
        }
    }

    /// The lines `script` prints that start with `>`. With `tostop`, printing
    /// from the background is enough to be stopped, so a line may be missing,
    /// and when it is the shell that was stopped it is killed in the end.
    fn printed(script: &str) -> Option<Vec<String>> {
        let _lock = one_at_a_time();
        if !has_program("script") || !has_program("timeout") {
            return None;
        }
        let this = std::env::current_exe().ok()?;
        // Set out here, because the shell puts the terminal back as it found it
        // after every command.
        let command = format!(
            "stty tostop; '{}' --exact tests::terminal::shell; :",
            this.display()
        );
        let output = Command::new("timeout")
            .args(["-s", "KILL", "20", "script", "-qec", &command, "/dev/null"])
            .env("SHELL", "/bin/sh")
            .env(SCRIPT, script)
            .env("SWAGSH_TEST_EXE", this)
            .stdin(std::process::Stdio::null())
            .output()
            .ok()?;
        let output = String::from_utf8_lossy(&output.stdout).replace('\r', "");
        let lines = output.lines().filter(|line| line.starts_with('>'));
        Some(lines.map(ToOwned::to_owned).collect())
    }

    /// A script's commands are in the script's process group. The shell makes
    /// one of its own, which is in the background until it has the terminal,
    /// and asking for it from there is only allowed with `SIGTTOU` ignored.
    #[test]
    fn a_script_can_start_the_shell() {
        if let Some(lines) = printed("echo '>started'") {
            assert_eq!(lines, [">started"]);
        }
    }

    /// A command may use the terminal before the shell has got round to
    /// handing it over, as `vi` does.
    #[test]
    fn a_command_has_the_terminal_from_the_start() {
        let script = "/bin/echo '>command'
             (echo '>subshell')
             echo '>pipeline' | cat
             /bin/echo '>last' | /bin/cat";
        if let Some(lines) = printed(script) {
            assert_eq!(lines, [">command", ">subshell", ">pipeline", ">last"]);
        }
    }

    /// One started with `&` stops, and the terminal stays with whoever is
    /// using it. `fg` is what gives it the terminal.
    #[test]
    fn a_shell_in_the_background_leaves_the_terminal_alone() {
        // Straight to the terminal, because what this program prints about its
        // tests would be enough to stop it.
        let script = format!(
            "{SCRIPT}='echo \">inner\" >/dev/tty' \"$SWAGSH_TEST_EXE\" --exact \\
                 tests::terminal::forked_shell >/dev/null 2>&1 &
             sleep 0.5; /bin/echo '>outer'; fg"
        );
        if let Some(lines) = printed(&script) {
            assert_eq!(lines, [">outer", ">inner"]);
        }
    }
}

/// Finding where a `$(...)` ends without parsing it.
mod scanning {
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    use super::var;
    use crate::lexer::dollar_paren_len;
    use crate::parser::{Aliases, parse, parse_with_aliases};

    /// Whether `src`, if it is a whole script, is measured whole as the
    /// inside of a `$(...)`.
    fn measured_whole(src: &str) -> bool {
        let no_aliases = Rc::new(Aliases::default());
        if parse_with_aliases(src, no_aliases).is_err() {
            return true;
        }
        // The blank keeps `((` from starting a `$((`.
        let text = format!(" {src}\n) ) ] }} ' \" `\n)");
        dollar_paren_len(text.as_bytes()) == Some(src.len() + 2)
    }

    #[test]
    fn a_substitution_ends_where_its_script_does() {
        let pieces = [
            " ",
            " ",
            " ",
            " ",
            "\n",
            ";",
            "&&",
            "|",
            "&",
            "(",
            ")",
            "((",
            "))",
            "{ ",
            "}",
            "<<",
            "a",
            "x=",
            "a[",
            "]",
            "]=",
            "=(",
            "[1<<2]=",
            "#",
            "@(",
            "!(#",
            "*",
            "$",
            "$((",
            "$(",
            "${x",
            "\\\n",
            "\\",
            "'",
            "\"",
            "`",
            "[[ ",
            " ]]",
            " =~ ",
            "(#|;)",
            "(a|b)",
            "!",
            "case ",
            " in ",
            " esac",
            ";; ",
            "a) ",
            "(case) ",
            "for ",
            "for i ",
            "do ",
            " done",
            "((i=1<<2;;)) ",
            "if ",
            " then ",
            " fi",
            "while ",
            "time ",
            "-p ",
            "coproc ",
            "f() ",
            "function f ",
            "<(",
            ">",
            "2>&1",
            "&>",
            "<<<",
            "<<E\n)\nE\n",
            "<",
            "\r",
            "case a in ",
            "[[ a =~ ",
            "x=(",
        ];
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            usize::try_from(seed % n as u64).unwrap_or(0)
        };
        for _ in 0..300_000 {
            let src: String = (0..=next(9)).map(|_| pieces[next(pieces.len())]).collect();
            assert!(measured_whole(&src), "{src:?}");
        }
    }

    // Each has text that would end the substitution early, or never, read
    // by the rules of another construct: a `#` as a comment, a `<<` as a
    // here-document, a `case` as a reserved word.
    #[test]
    fn constructs_in_a_substitution_keep_their_own_rules() {
        for (src, want) in [
            ("x=$(set -f; echo !(#*))", "!(#*)"),
            ("x=$(a[1<<2]=5; echo ${a[4]}\n)", "5"),
            ("x=$(a=([1<<2]=q); echo ${a[4]}\n)", "q"),
            ("x=$(a=(\ncase\nin\n); echo ${#a[@]})", "2"),
            ("x=$(for ((i=1<<2; i<6; i++)); do echo -n $i\ndone)", "45"),
            ("x=$([[ '#a' =~ ^(#|;) ]] && echo yes)", "yes"),
            ("x=$([[ ab =~ `echo a b | tr -d ' '` ]] && echo yes)", "yes"),
            ("x=$(case b in a) ;; case) ;; b) echo B;; esac)", "B"),
            ("x=$(case b in (case) ;; (b) echo B;; esac)", "B"),
            ("x=$(for i do case a in a) ;; esac; done; echo k)", "k"),
        ] {
            assert_eq!(var(src, "x"), want, "{src}");
        }
    }

    #[test]
    fn a_reserved_word_after_an_assignment_is_the_command() {
        assert!(parse("a=1 done b=(c)").is_err());
        assert!(parse("a=1 b=(c) done").is_ok());
    }

    // A `$((` that is no command is read twice. Nested, or one after
    // another, that must not double the work each time.
    #[test]
    fn unclosed_arithmetic_is_measured_in_one_pass() {
        let start = Instant::now();
        for src in [
            "[$([$&([\x01$((\0[${()".repeat(100),
            "$((k$((o$(($((R$(($".repeat(200),
            "$((".repeat(100_000),
            "\"${".repeat(100_000),
            "a[$(".repeat(100_000),
        ] {
            assert!(parse(&format!("echo {src}")).is_err());
            assert!(crate::expand::eval_arith(&format!("a[{src}")).is_err());
        }
        assert!(start.elapsed() < Duration::from_secs(20));
    }
}

/// Commands run in a forked stage behave as they do in the shell itself.
mod forked_stages {
    use super::var;

    fn check(cases: &[(&str, &str)]) {
        for (src, want) in cases {
            assert_eq!(var(&format!("x=$({src})"), "x"), *want, "{src}");
        }
    }

    #[test]
    fn functions_have_their_scope() {
        check(&[
            (
                "f() { local fsv=1; echo $fsv $#; }; f a b | cat; echo [$fsv]",
                "1 2\n[]",
            ),
            ("f() { local v=1; echo $v; }; f & wait", "1"),
            ("f() { g; }; g() { echo ${FUNCNAME[*]}; }; f | cat", "g f"),
            ("f() { trap 'echo r' RETURN; }; f | cat", "r"),
            ("f() { echo $v; local v; echo $v; }; v=7 f | cat", "7\n7"),
        ]);
    }

    #[test]
    fn an_assignment_has_its_substitutions_status() {
        check(&[
            ("v=$(exit 3) | :; echo ${PIPESTATUS[0]}", "3"),
            ("v=$(exit 3) & wait $!; echo $?", "3"),
        ]);
    }

    #[test]
    fn a_substitution_keeps_its_negation() {
        check(&[
            ("v=$(! true); echo $?", "1"),
            ("v=$(! false); echo $?", "0"),
        ]);
    }

    #[test]
    fn a_substitution_is_one_subshell() {
        check(&[
            ("echo $BASH_SUBSHELL", "1"),
            ("echo $(:; echo $BASH_SUBSHELL)", "2"),
            ("cat <(:; echo $BASH_SUBSHELL)", "2"),
        ]);
    }

    #[test]
    fn debug_traps_run_before_each_stage() {
        check(&[("trap 'echo d >&2' DEBUG; { : | :; } 2>&1", "d\nd")]);
    }
}

/// What `set -e` and the `ERR` trap make of a compound command's status.
mod compound_failures {
    use super::var;

    fn output(src: &str) -> String {
        var(&format!("x=$({src})"), "x")
    }

    #[test]
    fn a_failure_tested_inside_does_not_count_outside() {
        for src in [
            "{ false && :; }",
            "if :; then false && :; fi",
            "for i in 1; do false && :; done",
            "case a in a) false && :;; esac",
            "{ { false && :; }; } >/dev/null",
            "time { false && :; } 2>/dev/null",
        ] {
            let ran = output(&format!("trap 'echo err' ERR; set -e; {src}\necho after"));
            assert_eq!(ran, "after", "{src}");
        }
    }

    #[test]
    fn a_failure_counts_once() {
        for src in [
            "{ { false; }; }",
            "if :; then false; fi",
            "for i in 1; do (exit 2); done",
            "(false && :)",
            "{ ((0)); }",
            "f() { false && :; }; f",
            "{ :; } </nope/x",
            "{ { :; } </nope/x; }",
        ] {
            let ran = output(&format!("trap 'echo err' ERR; {{ {src}\n}} 2>/dev/null"));
            assert_eq!(ran, "err", "{src}");
            let ran = output(&format!("set -e; {{ {src}\n}} 2>/dev/null; echo after"));
            assert_eq!(ran, "", "{src}");
        }
    }

    #[test]
    fn errtrace_reaches_a_lone_command_in_a_substitution() {
        assert_eq!(output("set -E; trap 'echo err' ERR; echo $(false)"), "err");
    }
}

#[test]
fn a_local_of_a_prefix_assignment_starts_with_its_value() {
    let src = "x=$(f() { local v; printf [$v]; v=8; }; unset v; v=7 f; printf [$v]; export v=6; f; v=5 f; printf [$v])";
    assert_eq!(var(src, "x"), "[7][][][5][6]");
}

#[test]
fn a_prefix_assignment_to_exec_is_undone() {
    assert_eq!(var("x=$(unset v; v=7 exec 2>&1; echo [$v])", "x"), "[]");
}

#[test]
fn commands_need_a_separator() {
    use crate::parser::parse;
    for src in [
        "echo \\*(b)",
        "x=\\*(b)",
        "[[ a == \\!(b) ]]",
        "x=$(echo \\*(b))",
        "x=$(echo a (b))",
        "echo a (b)",
        "{ :; } echo",
        "(:) echo",
        "if :; then (:) :; fi",
        "f() { :; } :",
    ] {
        assert!(parse(src).is_err(), "{src}");
    }
    assert!(parse("[[ a == \\\\*(b) ]]; x=$(echo \\\\*(b))").is_ok());
    assert!(parse("f() { (:); }; { f & f; } & if :; then { :; } fi; ((1)); (f)").is_ok());
}

#[test]
fn noexec_runs_no_part_of_a_script() {
    for src in [
        "echo a | cat",
        "echo a & wait",
        "{ echo a; } | cat",
        "echo $(echo a >&2) | cat",
        "! echo a | cat",
        "time echo a | cat",
        "coproc echo a",
        "f() { echo a; }; f | cat; f &",
    ] {
        assert_eq!(var(&format!("x=$(set -n; {src} 2>&1)"), "x"), "", "{src}");
        assert_eq!(var(&format!("x=$(set -n\n{src}\n)"), "x"), "", "{src}");
    }
}

#[test]
fn a_loop_variable_is_a_plain_name() {
    use crate::parser::parse;
    for name in ["1x", "a.b", "$x", "\"a\"", "<(:)", "a[1]"] {
        assert!(
            parse(&format!("for {name} in a; do :; done")).is_err(),
            "{name}"
        );
        assert!(
            parse(&format!("select {name} in a; do :; done")).is_err(),
            "{name}"
        );
    }
    assert!(parse("for if in a; do :; done").is_ok());
}

#[test]
fn times_past_2038_are_formatted() {
    let src = "x=$(TZ=UTC printf '%(%Y-%m-%d)T' 4102444800)";
    assert_eq!(var(src, "x"), "2100-01-01");
}

#[test]
fn a_dollar_before_quoted_text_in_a_pattern_stays_apart() {
    for (cond, printed) in [
        ("a =~ $\\&", "$\\&"),
        ("a =~ $\\ b", "$\\ b"),
        ("a =~ a$\\'b", "a$\\'b"),
        ("a =~ ($\n)", "('$\n')"),
        ("a =~ ('b'$\n)", "('b$\n')"),
        ("a =~ 'b'$`:`", "'b$'$(:)"),
        ("a =~ $\\$$b", "$\\$${b}"),
        ("a =~ ($\\&$\n)", "($\\&'$\n')"),
        ("a =~ ^a$", "^a$"),
    ] {
        let src = format!("f() {{ [[ {cond} ]]; }}; x=$(declare -f f)");
        let once = var(&src, "x");
        assert!(once.contains(&format!("=~ {printed} ]]")), "{once}");
        assert_eq!(var(&format!("{once}\nx=$(declare -f f)"), "x"), once);
    }
}

#[test]
fn a_new_timezone_is_used_at_once() {
    let src = "x=$(export TZ=UTC; printf '%(%H)T ' 0; TZ=JST-9; printf '%(%H)T ' 0; TZ=UTC printf '%(%H)T' 0)";
    assert_eq!(var(src, "x"), "00 09 00");
}

mod braces {
    use std::time::{Duration, Instant};

    use crate::brace::expand;

    #[test]
    fn an_item_does_not_join_what_follows() {
        let words = |raw| expand(raw).unwrap_or_default().join(" ");
        assert_eq!(words("{a$,b}{c,d}"), "a$c a$d bc bd");
        assert_eq!(words("{a,{b,c}{1..2}}x"), "ax b1x b2x c1x c2x");
    }

    // The limits are checked before the work is done, and nesting is read
    // once, not once a level.
    #[test]
    fn too_many_words_are_refused_at_once() {
        let start = Instant::now();
        let deep = 100_000;
        for raw in [
            "{1..9999999}{a,b}{0001..9999}{1..9999999}".repeat(50),
            "{a..z}".repeat(100),
            "{,}".repeat(100),
            format!("{{1..1048576}}{}", "x".repeat(100)),
            "{a,".repeat(deep) + &"}".repeat(deep),
        ] {
            assert!(expand(&raw).is_none());
        }
        let nested = "{".repeat(deep) + "1..2" + &"}".repeat(deep);
        assert_eq!(expand(&nested).map(|words| words.len()), Some(2));
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}

#[test]
fn help_lists_every_command_line_option_once() {
    use clap::CommandFactory as _;
    let help = crate::cli::Cli::command().render_help().to_string();
    assert!(help.contains("-n, --dry-run"), "{help}");
    let mut seen = std::collections::HashSet::new();
    for line in help.lines().filter(|l| l.trim_start().starts_with('-')) {
        let flags = line.trim().split("  ").next().unwrap_or_default();
        for flag in flags.split(", ") {
            assert!(seen.insert(flag.to_owned()), "{flag} twice: {help}");
        }
    }
    for letter in ('a'..='z').chain('A'..='Z') {
        if crate::builtins::is_command_line_option(letter, true) {
            assert!(seen.contains(&format!("-{letter}")), "-{letter}: {help}");
        }
    }
}

#[test]
fn unknown_command_line_options_are_not_operands() {
    let split = |args: &[&str]| crate::cli::split_set_options(args.iter().map(|&a| a.to_owned()));
    let words = |words: &[&str]| words.iter().map(|&w| w.to_owned()).collect::<Vec<_>>();
    assert_eq!(split(&["+Z", "x"]), (words(&["--", "x"]), words(&["+Z"])));
    assert_eq!(split(&["+h", "x"]), (words(&["--", "x"]), words(&["+h"])));
    assert_eq!(split(&["-eZ", "x"]).0, words(&["-Z", "--", "x"]));
}

#[test]
fn trace_prefix_substitutions_are_not_traced() {
    for sub in ["$(echo P)", "`echo P`"] {
        let src = format!("t=$({{ PS4='+{sub} '; set -x; echo z; }} 2>&1)");
        assert_eq!(var(&src, "t"), "+P echo z\nz", "{sub}");
    }
}

#[test]
fn verbose_echoes_whole_lines() {
    let src = "verbose_out=$({ set -v; eval 'echo b'; } 2>&1)";
    assert_eq!(var(src, "verbose_out"), "echo b\nb");
}

// Everything here is in `$( )`: traps and jobs are the process's.
mod jobs_and_signals {
    use super::*;

    #[test]
    fn a_background_list_is_not_waited_for() {
        let sh = run(
            "a=$(sleep 30 >/dev/null && : & kill $!; wait $!; echo $?)\nb=$(! true & wait $!; echo $?)\n\
             c=$({ exit 4; } || exit 5 & wait $!; echo $?)",
        );
        all(&sh, &[("a", "143"), ("b", "1"), ("c", "4")]);
    }

    #[test]
    fn programs_inherit_what_trap_ignores() {
        for sig in ["QUIT", "INT", "PIPE", "TERM"] {
            for run in ["%", "(%)", ": | %", "x=$(%); echo $x", "% & wait"] {
                let sh = format!("sh -c 'kill -{sig} $$; echo alive'");
                let src = format!("a=$(trap '' {sig}; {})", run.replace('%', &sh));
                assert_eq!(var(&src, "a"), "alive", "{src}");
            }
        }
    }

    #[test]
    fn a_stopped_command_is_still_waited_for() {
        let src = "a=$(sh -c '(sleep 0.2; kill -CONT $$) & kill -STOP $$; exit 3'; echo $?)";
        assert_eq!(var(src, "a"), "3");
    }

    #[test]
    fn job_specs() {
        let sh = run(
            "a=$(sleep 30 & sleep 31 & for j in %% %+ %- %1 '%?31'; do jobs $j; done; \
             kill %1 '%?31'; wait)\n\
             b=$(sleep 30 & kill %sl; wait %1; echo $?)\n\
             c=$(sleep 30 & sleep 31 & { kill %sl; jobs %x; } 2>&1; kill %1 %2)\n\
             d=$(sleep 30 & sleep 31 & kill -STOP $(jobs -p %1); sleep 0.2; jobs %+; kill %1 %2)",
        );
        let field = |name: &str| sh.env.get(name).unwrap_or_default();
        let seconds: Vec<String> = field("a")
            .lines()
            .filter_map(|l| l.split("sleep ").nth(1).map(|s| s[..2].to_owned()))
            .collect();
        assert_eq!(seconds, ["31", "31", "30", "30", "31"]);
        assert_eq!(field("b"), "143");
        assert!(
            field("c").contains("%sl: ambiguous job spec"),
            "{}",
            field("c")
        );
        assert!(field("c").contains("%x: no such job"), "{}", field("c"));
        assert!(field("d").starts_with("[1]+  Stopped"), "{}", field("d"));
    }
}

#[test]
fn a_break_in_a_loop_condition_ends_the_loop() {
    let sh = run("a=0; while break; do :; done; a=1\n\
         i=0; until [ $((i += 1)) = 2 ] && break; do :; done\n\
         for x in 1 2; do while continue 2; do :; done; b=no; done");
    all(&sh, &[("a", "1"), ("i", "2"), ("x", "2")]);
    assert_eq!(sh.env.get("b"), None);
}

#[test]
fn double_quotes_in_arithmetic_are_dropped() {
    let sh = run(
        "x=3; a=$((\"$x\" + 1)); (( \"$x\" > 1 )) && b=gt; s=abcdef; c=${s:\"1\":2}\n\
         declare -A m=([k]=5 [\"a b\"]=7); k=k; d=$((m[\"$k\"] + m[\"a b\"]))\n\
         for ((i = \"0\"; i < \"2\"; i++)); do :; done",
    );
    all(
        &sh,
        &[
            ("a", "4"),
            ("b", "gt"),
            ("c", "bc"),
            ("d", "12"),
            ("i", "2"),
        ],
    );
}

#[test]
fn two_leading_slashes_stay() {
    let src = "a=$(cd //; pwd; cd //usr; pwd; cd ///usr; pwd; cd //usr/..; pwd)";
    assert_eq!(var(src, "a"), "//\n//usr\n/usr\n//");
}

#[test]
fn a_readonly_prefix_assignment_is_left_out() {
    let sh = run(
        "readonly q=1; f() { echo in $q; }\na=$(q=2 f 2>/dev/null; echo $?)\n\
         b=$(set -o posix; q=2 f 2>/dev/null; echo on)",
    );
    all(&sh, &[("a", "in 1\n0"), ("b", "")]);
}

#[test]
fn a_special_builtin_name_is_no_function_in_posix_mode() {
    let sh =
        run("a=$(set -o posix; export() { :; }; echo on) 2>/dev/null; s=$?\nexport() { b=1; }");
    all(&sh, &[("a", ""), ("s", "2")]);
}

#[test]
fn the_last_argument_and_the_time() {
    let sh = run(
        "f() { : q; }; : a b; a=$_; f z; b=$_; read -r _ c <<< 'x y'; : w; d=$_\n\
         EPOCHSECONDS=3; e=$((EPOCHSECONDS > 1000)); n=${#EPOCHREALTIME}\n\
         RANDOM=5; g=0; for i in 1 2 3; do ((g += RANDOM)); done; h=$((g > 0)); l=$((LINENO))",
    );
    all(
        &sh,
        &[
            ("a", "b"),
            ("b", "z"),
            ("c", "y"),
            ("d", "w"),
            ("e", "1"),
            ("n", "17"),
            ("h", "1"),
            ("l", "3"),
        ],
    );
}

#[test]
fn caller_names_the_line_and_function() {
    let sh = run("f() {\na=$(caller 0)\nb=$(caller)\ncaller 1\nc=$?\n}\ng() {\nf\n}\ng");
    all(&sh, &[("a", "8 g NULL"), ("b", "8 NULL"), ("c", "1")]);
}

#[test]
fn ignoreeof_is_an_option() {
    let sh = run(
        "set -o ignoreeof; [[ -o ignoreeof ]]; a=$?; set +o ignoreeof; [[ -o ignoreeof ]]; b=$?",
    );
    all(&sh, &[("a", "0"), ("b", "1")]);
}

#[test]
fn lists_need_a_command() {
    for src in [
        "{ }",
        "( )",
        "{\n}",
        "f() { }",
        "if; then :; fi",
        "if :; then fi",
        "if :; then :; else fi",
        "while do :; done",
        "until :; do done",
        "for i in a; do done",
        "for ((;;)); do done",
        "{ ; :; }",
        ": ; ; :",
        "echo $(;)",
        "for i in a; ; do :; done",
        "case a in; a) ;; esac",
        "cat <<<",
    ] {
        assert!(crate::parser::parse(src).is_err(), "{src}");
    }
    for src in [
        "",
        "x=$( )",
        "case a in a) ;; b) esac",
        "{ #c\n:\n}",
        "for i in a\n\ndo :\ndone",
        "for i; do :; done",
        ": &\n:",
        "cat <<< ''",
    ] {
        assert!(crate::parser::parse(src).is_ok(), "{src}");
    }
}

#[test]
fn an_unset_variable_in_arithmetic_fails_under_nounset() {
    for expr in [
        "echo $((no))",
        "((no))",
        "((no++))",
        "let no",
        "echo ${s: no}",
        "[[ no -eq 0 ]]",
        "x=no; echo $((x))",
        "echo ${a[no]}",
    ] {
        let src =
            format!("s=abc; a=(1); a=$(set -u; {expr}; echo on) 2>/dev/null; b=$({expr}; echo on)");
        let sh = run(&src);
        assert_eq!(sh.env.get("a").as_deref(), Some(""), "{expr}");
        assert!(
            sh.env.get("b").unwrap_or_default().ends_with("on"),
            "{expr}"
        );
    }
    assert_eq!(
        var(
            "x=$(set -u; echo $((0 && no)) $((n = 3)) $((RANDOM >= 0)))",
            "x"
        ),
        "0 3 1"
    );
}

#[test]
fn arithmetic_and_tests_see_the_shells_own_variables() {
    let sh = run(
        "false | true; a=$((PIPESTATUS[0] + 1)); b=$(echo $((BASH_SUBSHELL + 1))); c=$((BASHPID > 0))\n\
         [[ -v RANDOM && -v LINENO ]]; d=$?",
    );
    all(&sh, &[("a", "2"), ("b", "2"), ("c", "1"), ("d", "0")]);
}

#[test]
fn a_function_hides_a_special_builtin_outside_posix_mode() {
    let sh = run("export() { r=mine; }; export a=1; t=$(type -t export)");
    all(&sh, &[("r", "mine"), ("t", "function")]);
}

#[test]
fn a_loop_on_a_readonly_variable_fails_alone() {
    let sh = run("readonly q=1; for q in a b; do n=$n.; done; s=$?");
    all(&sh, &[("s", "1")]);
    assert_eq!(sh.env.get("n"), None);
}
