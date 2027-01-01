//! The Dockerfile Daytona's `Image` builder (and `Image.from_dockerfile`)
//! sends as `buildInfo.dockerfileContent`, turned into a [`Plan`] that Cua
//! builds with its own image layers (`ImageBuild`): one base image, then
//! `RUN` steps in order with the `ENV`, `WORKDIR` and `USER` in force.
//!
//! The grammar is [`cua_image::dockerfile`], the one every Cua build reads.
//! The instructions the SDK emits are in `daytona/common/image.py`
//! (Apache-2.0, SDK 0.225.0): `FROM`, `RUN`, `COPY <context archive path>
//! <dest>`, `ENV k=v`, `WORKDIR`, `ENTRYPOINT [..]`, `CMD [..]`, plus whatever
//! `dockerfile_commands` and `from_dockerfile` carry. What cannot be built is
//! refused with the instruction named.

use std::collections::BTreeMap;

pub use cua_image::dockerfile::shell_quote;
use cua_image::dockerfile::{self, ArgDecl, Dockerfile, Exec, Instr, expand};

/// Parses a Dockerfile.
pub fn parse(text: &str) -> Result<Dockerfile, String> {
    dockerfile::parse(text).map_err(|e| e.to_string())
}

/// What building the Dockerfile means for Cua.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Plan {
    /// The base image reference.
    pub from: String,
    /// `--platform` of FROM, if any.
    pub platform: Option<String>,
    /// Shell commands, in order (each already `cd`/`su`/`export`-wrapped).
    pub steps: Vec<Step>,
    /// Final `ENV`.
    pub env: BTreeMap<String, String>,
    pub workdir: Option<String>,
    pub user: Option<String>,
    pub ports: Vec<u16>,
    pub entrypoint: Option<Vec<String>>,
    pub cmd: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// A shell command run in the image as root.
    Run(String),
    /// A context file or directory copied in: archive path, destination, the
    /// user/mode to set.
    Copy {
        source: String,
        dest: String,
        chown: Option<String>,
        chmod: Option<String>,
        unpack: bool,
    },
}

/// The `PATH` an image starts with (what Docker's Debian and Ubuntu images
/// set), the value `$PATH` has until an `ENV` sets it.
const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// The variables a Dockerfile has set so far.
#[derive(Default)]
struct Scope {
    args: BTreeMap<String, String>,
    env: BTreeMap<String, String>,
    /// Both, as `$NAME` sees them: an `ENV` wins over an `ARG`.
    vars: BTreeMap<String, String>,
}

impl Scope {
    fn expand(&self, s: &str) -> String {
        expand(s, &self.vars)
    }

    fn declare(&mut self, decls: &[ArgDecl], build_args: &BTreeMap<String, String>) {
        for ArgDecl { name, default } in decls {
            // Without a default of its own it has the one declared before FROM.
            let v = build_args
                .get(name)
                .cloned()
                .or_else(|| default.as_ref().map(|d| self.expand(d)))
                .or_else(|| self.args.get(name).cloned())
                .unwrap_or_default();
            if !self.env.contains_key(name) {
                self.vars.insert(name.clone(), v.clone());
            }
            self.args.insert(name.clone(), v);
        }
    }
}

/// `path`, which is relative to `workdir` unless it is absolute.
fn absolute(workdir: Option<&str>, path: String) -> String {
    if path.starts_with('/') {
        return path;
    }
    format!("{}/{path}", workdir.unwrap_or("/").trim_end_matches('/'))
}

/// The command that makes the directory of a `WORKDIR`, run as root. As in
/// Docker, the directories it makes, those on the way included, belong to the
/// `USER` in force; one that is there already, such as `/etc`, keeps its owner.
fn make_workdir(dir: &str, user: Option<&str>) -> String {
    let dir = shell_quote(dir);
    let owner = match user.unwrap_or_default() {
        "" | "root" | "0" => return format!("mkdir -p {dir}"),
        u if u.contains(':') => u.to_string(),
        // Without a group: the one of the same number, or the user's own.
        u if u.bytes().all(|b| b.is_ascii_digit()) => format!("{u}:{u}"),
        u => format!("{u}:"),
    };
    let owner = shell_quote(&owner);
    // `new/..` is there once `new` is, hence the second look.
    format!(
        r#"set -e; make_dir() {{ if [ -d "$1" ]; then return 0; fi; make_dir "$(dirname -- "$1")"; if [ -d "$1" ]; then return 0; fi; mkdir -- "$1"; chown -h -- {owner} "$1"; }}; make_dir {dir}"#
    )
}

/// The argv of a command, whose shell form `shell` runs (`/bin/sh` if `None`).
fn argv(kw: &str, e: &Exec, shell: Option<&[String]>) -> Result<Vec<String>, String> {
    match e {
        Exec::Shell(line) if line.is_empty() => Err(format!("{kw} needs a command")),
        Exec::Shell(line) => {
            let mut argv = shell.map_or_else(|| vec!["/bin/sh".into(), "-c".into()], <[_]>::to_vec);
            argv.push(line.clone());
            Ok(argv)
        }
        Exec::Argv(argv) => Ok(argv.clone()),
    }
}

/// `argv` as a shell command.
fn command_line(argv: &[String]) -> String {
    let words: Vec<_> = argv.iter().map(|a| shell_quote(a)).collect();
    words.join(" ")
}

/// Walks the instructions and resolves ARG/ENV/WORKDIR/USER/SHELL into the
/// steps.
/// `build_args` are the values `ARG` may take (none from the SDK).
pub fn plan(df: &Dockerfile, build_args: &BTreeMap<String, String>) -> Result<Plan, String> {
    let mut sc = Scope::default();
    sc.declare(&df.global_args, build_args);
    let mut p = Plan {
        from: sc.expand(&df.from.reference),
        platform: df.from.platform.clone(),
        ..Plan::default()
    };
    // Not in `env`: what the file does not set is the image's own to say.
    sc.vars.insert("PATH".into(), DEFAULT_PATH.into());
    // The last SHELL: what runs the shell forms after it.
    let mut shell: Option<&[String]> = None;
    for located in &df.instructions {
        match &located.instr {
            Instr::Arg(decls) => sc.declare(decls, build_args),
            Instr::Env(kv) => {
                // No value sees the others of its own instruction.
                let set: Vec<_> = kv.iter().map(|(k, v)| (k.clone(), sc.expand(v))).collect();
                sc.vars.extend(set.iter().cloned());
                sc.env.extend(set);
            }
            Instr::Workdir(w) => {
                let w = absolute(p.workdir.as_deref(), sc.expand(w));
                p.steps.push(Step::Run(make_workdir(&w, p.user.as_deref())));
                p.workdir = Some(w);
            }
            Instr::User(u) => p.user = Some(sc.expand(u)),
            Instr::Run(command) => {
                let mut script = String::new();
                for (k, v) in sc.args.iter().chain(&sc.env) {
                    script.push_str(&format!("export {k}={}; ", shell_quote(v)));
                }
                if let Some(w) = &p.workdir {
                    script.push_str(&format!("cd {} && ", shell_quote(w)));
                }
                match (command, shell) {
                    // The step is run by a shell already.
                    (Exec::Shell(line), None) => script.push_str(line),
                    (Exec::Shell(_), Some(_)) => {
                        script.push_str(&command_line(&argv("RUN", command, shell)?));
                    }
                    (Exec::Argv(argv), _) => script.push_str(&command_line(argv)),
                }
                let line = match p.user.as_deref() {
                    Some(u) if u != "root" && u != "0" => {
                        let name = u.split(':').next().unwrap_or(u);
                        if !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()) {
                            // `USER <uid>` in Docker runs the step as that
                            // UID, but `su` takes a user name only (passing
                            // "1000" to `su` fails with "user 1000 does not
                            // exist" on every system). Look the name up in
                            // /etc/passwd at build time; the step fails with
                            // a clear message when the UID has no entry (a
                            // `useradd -u <uid>` earlier in the file gives
                            // one, as Docker's own examples do).
                            let uid = shell_quote(name);
                            format!(
                                "_u=$(awk -F: -v u={uid} '$3==u{{print $1; exit}}' /etc/passwd); \
                                 if [ -z \"$_u\" ]; then echo \"USER {uid}: no /etc/passwd entry for this UID; add one with useradd before RUN\" >&2; exit 1; fi; \
                                 su -s /bin/sh \"$_u\" -c {}",
                                shell_quote(&script)
                            )
                        } else {
                            format!(
                                "su -s /bin/sh {} -c {}",
                                shell_quote(name),
                                shell_quote(&script)
                            )
                        }
                    }
                    _ => script,
                };
                p.steps.push(Step::Run(line));
            }
            Instr::Copy(c) => {
                let dest = absolute(p.workdir.as_deref(), sc.expand(&c.dest));
                // One that expands to nothing is as good as not given.
                let flag = |v: &Option<String>| {
                    let v = v.as_ref().map(|v| sc.expand(v));
                    v.filter(|v| !v.is_empty())
                };
                for s in &c.sources {
                    p.steps.push(Step::Copy {
                        source: sc.expand(s),
                        dest: dest.clone(),
                        chown: flag(&c.chown),
                        chmod: flag(&c.chmod),
                        unpack: c.add,
                    });
                }
            }
            Instr::Expose(ports) => {
                for port in ports {
                    let port = sc.expand(port);
                    let number = port.split('/').next().unwrap_or_default();
                    p.ports.push(
                        number
                            .parse()
                            .map_err(|_| format!("invalid port {port:?}"))?,
                    );
                }
            }
            Instr::Entrypoint(e) => p.entrypoint = Some(argv("ENTRYPOINT", e, shell)?),
            Instr::Cmd(e) => p.cmd = Some(argv("CMD", e, shell)?),
            Instr::Shell(argv) => shell = Some(argv),
            // Metadata that does not change what runs at build time.
            Instr::Label(_) | Instr::Volume(_) | Instr::StopSignal(_) | Instr::Healthcheck(_) => {}
        }
    }
    p.env = sc.env;
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn cfg() -> ProptestConfig {
        ProptestConfig::with_cases(
            std::env::var("PROPTEST_CASES")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(64),
        )
    }

    #[test]
    fn what_the_sdk_emits() {
        // Image.debian_slim("3.12").pip_install("numpy").env({"A": "b c"}).workdir("/w")
        let t = "FROM python:3.12-slim-bookworm\nRUN python -m pip install numpy\nENV A='b c'\nWORKDIR /w\nCOPY home/u/f.txt /w/f.txt\nENTRYPOINT [\"sleep\", \"infinity\"]\n";
        let p = planned(t);
        assert_eq!(p.from, "python:3.12-slim-bookworm");
        assert_eq!(p.env["A"], "b c");
        assert_eq!(p.workdir.as_deref(), Some("/w"));
        assert_eq!(
            p.entrypoint.as_deref(),
            Some(&["sleep".to_string(), "infinity".into()][..])
        );
        assert!(
            matches!(&p.steps[0], Step::Run(s) if s.starts_with("export ") || s.contains("pip install"))
        );
        assert!(p.steps.iter().any(|s| matches!(s, Step::Copy { source, dest, .. } if source == "home/u/f.txt" && dest == "/w/f.txt")));
    }

    #[test]
    fn continuations_comments_and_json_forms() {
        let t = "# c\nFROM a:b\nRUN apt-get update && \\\n    apt-get install -y \\\n  # inner comment\n    curl\nCMD [\"echo\", \"it's\"]\nRUN [\"echo\", \"a b\"]\n";
        let p = planned(t);
        let [Step::Run(r), Step::Run(echo)] = p.steps.as_slice() else {
            panic!("{:?}", p.steps)
        };
        assert!(
            r.starts_with("apt-get update &&")
                && r.contains("apt-get install -y")
                && r.ends_with("curl"),
            "{r}"
        );
        assert!(!r.contains("inner comment"), "{r}");
        assert_eq!(echo, "echo 'a b'");
        assert_eq!(p.cmd.unwrap(), ["echo", "it's"]);
    }

    #[test]
    fn refuses_what_it_cannot_build() {
        for bad in [
            "FROM a\nCOPY --from=b /x /y",
            "FROM a\nONBUILD RUN x",
            "FROM a\nRUN --mount=type=cache x",
            "FROM a\nADD http://x/y /z",
            "FROM a\nFROM b",
            "RUN x",
            "FROM a\nBOGUS x",
            "FROM a\nCMD",
            "FROM a\nEXPOSE http",
        ] {
            let r = parse(bad).and_then(|d| plan(&d, &BTreeMap::new()).map(|_| ()));
            assert!(r.is_err(), "{bad:?} should be refused");
        }
    }

    #[test]
    fn arg_env_substitution_and_user() {
        let t = "ARG V=3.12\nFROM python:${V}\nENV P=/opt/${V}\nUSER app\nRUN echo $P\n";
        let p = plan(&parse(t).unwrap(), &BTreeMap::new()).unwrap();
        assert_eq!(p.from, "python:3.12");
        assert_eq!(p.env["P"], "/opt/3.12");
        let Step::Run(s) = p.steps.last().unwrap() else {
            panic!()
        };
        assert!(s.starts_with("su -s /bin/sh app -c "), "{s}");
    }

    fn planned(t: &str) -> Plan {
        plan(&parse(t).unwrap(), &BTreeMap::new()).unwrap()
    }

    /// The Dockerfile reference's own example: `ARG V` after FROM has the
    /// default given before it.
    #[test]
    fn an_arg_declared_again_after_from_keeps_its_default() {
        let p = planned("ARG V=3.12\nFROM python:$V\nARG V\nRUN echo $V\nENV P=/opt/$V\n");
        assert_eq!(p.steps, [Step::Run("export V=3.12; echo $V".into())]);
        assert_eq!(p.env["P"], "/opt/3.12");
    }

    #[test]
    fn an_arg_default_may_name_an_earlier_arg() {
        let p = planned("ARG V=3.12\nARG IMAGE=python:${V}-slim\nFROM $IMAGE\n");
        assert_eq!(p.from, "python:3.12-slim");
    }

    #[test]
    fn one_arg_instruction_declares_all_its_names() {
        let p = planned("ARG NAME=python TAG=3.12\nFROM $NAME:$TAG\n");
        assert_eq!(p.from, "python:3.12");
    }

    #[test]
    fn an_env_wins_over_a_later_arg() {
        let p = planned("FROM a\nENV V=env\nARG V=arg\nWORKDIR /$V\n");
        assert_eq!(p.workdir.as_deref(), Some("/env"));
    }

    #[test]
    fn the_old_env_form_drops_quotes_and_keeps_spaces() {
        for (line, value) in [
            ("ENV A \"b c\"", "b c"),
            ("ENV A b  c", "b  c"),
            ("ENV A 'x=1' y", "x=1 y"),
        ] {
            assert_eq!(planned(&format!("FROM a\n{line}\n")).env["A"], value);
        }
    }

    #[test]
    fn a_word_may_go_on_in_the_next_line() {
        let p = planned("FROM a\nENV P=/usr/bin:\\\n/opt/bin\nRUN echo a \\\n  b\n");
        assert_eq!(p.env["P"], "/usr/bin:/opt/bin");
        let Step::Run(s) = &p.steps[0] else { panic!() };
        assert!(s.ends_with("echo a   b"), "{s}");
    }

    /// `Image.env({"PASSWORD": "pa$word"})` comes in single quotes: Docker
    /// expands `$NAME` in double quotes and bare words only.
    #[test]
    fn a_quoted_or_escaped_dollar_is_not_a_variable() {
        for (word, value) in [
            ("'pa$word'", "pa$word"),
            ("'${word}'", "${word}"),
            ("pa\\$word", "pa$word"),
            ("\"pa\\$word\"", "pa$word"),
            ("\"pa$word\"", "paW"),
            ("pa$word'$word'", "paW$word"),
        ] {
            let p = planned(&format!(
                "FROM a\nENV word=W\nENV NEW={word}\nENV OLD {word}\nARG ARG={word}\nENV FROM_ARG=$ARG\nCOPY {word} /{word}\nUSER {word}\nWORKDIR /{word}\n"
            ));
            for name in ["NEW", "OLD", "FROM_ARG"] {
                assert_eq!(p.env[name], value, "{name} of {word}");
            }
            let Step::Copy { source, dest, .. } = &p.steps[0] else {
                panic!("{:?}", p.steps)
            };
            assert_eq!((source.as_str(), dest), (value, &format!("/{value}")));
            assert_eq!(p.user.as_deref(), Some(value), "{word}");
            assert_eq!(p.workdir, Some(format!("/{value}")), "{word}");
        }
    }

    #[test]
    fn workdir_and_user_are_the_whole_line_without_its_quotes() {
        for line in ["\"/my app\"", "'/my app'", "/my\\ app", "/my app"] {
            let p = planned(&format!("FROM a\nWORKDIR {line}\n"));
            assert_eq!(p.workdir.as_deref(), Some("/my app"), "{line}");
            assert_eq!(p.steps, [Step::Run("mkdir -p '/my app'".into())]);
        }
        let p = planned("FROM a\nUSER \"app\"\n");
        assert_eq!(p.user.as_deref(), Some("app"));
    }

    #[test]
    fn copy_flags_are_unquoted_and_expanded() {
        for (flags, owner, mode) in [
            (
                "--chown=\"app:app\" --chmod='755'",
                Some("app:app"),
                Some("755"),
            ),
            (
                "--chown=$WHO:${WHO} --chmod=$MODE",
                Some("app:app"),
                Some("640"),
            ),
            (
                "--chown=\"$WHO\" --chmod=\"${MODE}\"",
                Some("app"),
                Some("640"),
            ),
            ("--chown=\"${NONE:-a b}\"", Some("a b"), None),
            ("--chown=$NONE --chmod=$NONE", None, None),
        ] {
            let p = planned(&format!(
                "FROM a\nARG MODE=640\nENV WHO=app\nCOPY {flags} f /f\n"
            ));
            let [
                Step::Copy {
                    source,
                    chown,
                    chmod,
                    ..
                },
            ] = p.steps.as_slice()
            else {
                panic!("{:?}", p.steps)
            };
            assert_eq!(source, "f", "{flags}");
            assert_eq!(
                (chown.as_deref(), chmod.as_deref()),
                (owner, mode),
                "{flags}"
            );
        }
    }

    #[test]
    fn the_escape_directive_is_followed() {
        let p = planned("# escape=`\nFROM a\nENV P=C:\\app\nRUN echo a `\n  b\n");
        assert_eq!(p.env["P"], "C:\\app");
        assert_eq!(
            p.steps,
            [Step::Run("export P='C:\\app'; echo a   b".into())]
        );
    }

    /// The Dockerfile reference's own example.
    #[test]
    fn values_of_one_env_do_not_see_each_other() {
        let p = planned("FROM a\nENV abc=hello\nENV abc=bye def=$abc\nENV ghi=$abc\n");
        assert_eq!(
            (&*p.env["abc"], &*p.env["def"], &*p.env["ghi"]),
            ("bye", "hello", "bye")
        );
    }

    #[test]
    fn ports_are_expanded() {
        let p = planned("FROM a\nARG PORT=8080\nEXPOSE $PORT 53/udp\n");
        assert_eq!(p.ports, [8080, 53]);
    }

    #[test]
    fn a_shift_in_quotes_is_not_a_here_document() {
        let p = planned("FROM a\nRUN python -c 'n = 3; print(1 <<n)'\n");
        assert_eq!(
            p.steps,
            [Step::Run("python -c 'n = 3; print(1 <<n)'".into())]
        );
    }

    #[test]
    fn a_word_in_a_substitution_may_name_another() {
        let p = planned(
            "ARG V=3.12\nFROM ${IMAGE:-python:${V}}\nENV LIB=/opt/lib\nENV LIB=/new${LIB:+:$LIB}\n",
        );
        assert_eq!(p.from, "python:3.12");
        assert_eq!(p.env["LIB"], "/new:/opt/lib");
    }

    /// The script of the last step, which must be a `RUN`.
    fn last_run(p: &Plan) -> &str {
        match p.steps.last() {
            Some(Step::Run(s)) => s,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn shell_runs_the_shell_forms_after_it() {
        let p = planned(
            "FROM a\nRUN one\nSHELL [\"/bin/bash\", \"-o\", \"pipefail\", \"-c\"]\nRUN echo 'a b' | cat\nRUN [\"echo\", \"a b\"]\nSHELL [\"/bin/sh\", \"-c\"]\nRUN two && three\n",
        );
        assert_eq!(
            p.steps,
            [
                "one",
                "/bin/bash -o pipefail -c 'echo '\\''a b'\\'' | cat'",
                "echo 'a b'",
                "/bin/sh -c 'two && three'",
            ]
            .map(|s| Step::Run(s.into()))
        );
    }

    /// As in Docker, `CMD` and `ENTRYPOINT` keep the shell in force where they
    /// are, and the exec form has none.
    #[test]
    fn shell_is_part_of_a_shell_form_cmd_and_entrypoint() {
        let bash = "SHELL [\"/bin/bash\", \"-lc\"]";
        for kw in ["CMD", "ENTRYPOINT"] {
            for (lines, want) in [
                (format!("{kw} a b"), vec!["/bin/sh", "-c", "a b"]),
                (format!("{bash}\n{kw} a b"), vec!["/bin/bash", "-lc", "a b"]),
                (format!("{kw} a b\n{bash}"), vec!["/bin/sh", "-c", "a b"]),
                (format!("{bash}\n{kw} [\"a\", \"b\"]"), vec!["a", "b"]),
            ] {
                let p = planned(&format!("FROM x\n{lines}\n"));
                let got = if kw == "CMD" { p.cmd } else { p.entrypoint };
                assert_eq!(got.unwrap(), want, "{lines}");
            }
        }
        let empty = parse(&format!("FROM x\n{bash}\nCMD\n")).unwrap();
        assert!(plan(&empty, &BTreeMap::new()).is_err());
    }

    #[test]
    fn a_user_runs_the_shell_too() {
        let p = planned("FROM a\nSHELL [\"/bin/bash\", \"-c\"]\nUSER app\nRUN x\n");
        assert_eq!(last_run(&p), "su -s /bin/sh app -c '/bin/bash -c x'");
    }

    /// `USER <uid>` is a bare number in Docker; `su` takes a user name only.
    /// Passing "1000" to `su` fails with "user 1000 does not exist" on every
    /// system, so the step must look the name up in /etc/passwd at build time
    /// (`su -s /bin/sh 1000 -c ...` is the bug this guards against).
    #[test]
    fn a_numeric_user_is_resolved_against_etc_passwd_before_su() {
        for (line, uid) in [
            ("FROM a\nUSER 1000\nRUN id\n", "1000"),
            ("FROM a\nUSER 1000:1000\nRUN id\n", "1000"),
            ("FROM a\nUSER 33\nRUN id\n", "33"),
        ] {
            let p = planned(line);
            let run = last_run(&p);
            assert!(
                !run.starts_with(&format!("su -s /bin/sh {uid} -c ")),
                "{line}: {run}"
            );
            assert!(
                run.contains("/etc/passwd") && run.contains("su -s /bin/sh \"$_u\" -c "),
                "{line}: {run}"
            );
            assert!(run.contains(&format!("u={uid}")), "{line}: {run}");
        }
    }

    /// The resolved `su` script actually switches to the named user at build
    /// time when `/etc/passwd` has the UID, and fails with a clear message
    /// when it does not.
    #[cfg(unix)]
    #[test]
    fn a_numeric_user_runs_the_step_under_the_named_user_from_passwd() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (bin, etc) = (root.join("bin"), root.join("etc"));
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&etc).unwrap();
        // A `su` stand-in that echoes the user name it is asked to switch to
        // (only root may invoke the real one). The script is passed after
        // `-s /bin/sh <user> -c`; any other shape is an unexpected invocation.
        let su = "#!/bin/sh\n\
                  if [ \"$1\" = '-s' ] && [ \"$2\" = '/bin/sh' ] && [ \"$4\" = '-c' ]; then\n\
                      printf 'su-as=%s\\n' \"$3\"; exit 0\n\
                  fi\n\
                  echo \"unexpected su invocation: $*\" >&2; exit 2\n";
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(bin.join("su"), su).unwrap();
        std::fs::set_permissions(bin.join("su"), PermissionsExt::from_mode(0o755)).unwrap();
        std::fs::write(
            etc.join("passwd"),
            "root:x:0:0:root:/root:/bin/sh\napp:x:1000:1000:App:/home/app:/bin/sh\n",
        )
        .unwrap();
        let run_as = |dockerfile: &str| -> (bool, String, String) {
            let p = planned(dockerfile);
            let out = std::process::Command::new("/bin/sh")
                .args([
                    "-c",
                    &last_run(&p).replace("/etc/passwd", etc.join("passwd").to_str().unwrap()),
                ])
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .output()
                .unwrap();
            (
                out.status.success(),
                String::from_utf8_lossy(&out.stdout).to_string(),
                String::from_utf8_lossy(&out.stderr).to_string(),
            )
        };
        let (ok, stdout, stderr) = run_as("FROM a\nUSER 1000\nRUN true\n");
        assert!(ok, "stdout={stdout} stderr={stderr}");
        assert!(stdout.contains("su-as=app"), "stdout={stdout}");
        let (ok, stdout, stderr) = run_as("FROM a\nUSER 1000:1000\nRUN true\n");
        assert!(ok, "stdout={stdout} stderr={stderr}");
        assert!(stdout.contains("su-as=app"), "stdout={stdout}");
        let (ok, _stdout, stderr) = run_as("FROM a\nUSER 4242\nRUN true\n");
        assert!(!ok, "a UID without a passwd entry must fail");
        assert!(stderr.contains("USER 4242"), "stderr={stderr}");
    }

    /// `$PATH` is that of the image, which only an `ENV` of the file makes a
    /// variable of the build.
    #[test]
    fn path_starts_as_the_one_of_the_image() {
        let base = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
        for line in [
            "ENV PATH=/opt/bin:$PATH",
            "ENV PATH=\"/opt/bin:${PATH}\"",
            "ENV PATH /opt/bin:$PATH",
            "ENV PATH=/opt/bin${PATH:+:$PATH}",
        ] {
            let p = planned(&format!("FROM a\n{line}\nRUN x\n"));
            let path = format!("/opt/bin:{base}");
            assert_eq!(p.env["PATH"], path, "{line}");
            assert_eq!(last_run(&p), format!("export PATH={path}; x"), "{line}");
        }
        let p = planned("FROM a\nENV PATH=/a:$PATH\nENV PATH=/b:$PATH\n");
        assert_eq!(p.env["PATH"], format!("/b:/a:{base}"));
        let p = planned("FROM a\nENV PATH=/only\n");
        assert_eq!(p.env["PATH"], "/only");
        let p = planned("FROM a\nRUN x\n");
        assert_eq!((p.env.len(), last_run(&p)), (0, "x"));
    }

    /// Runs the step of a `WORKDIR dir` after `USER user` in `sh`, and gives
    /// whether it worked and what it changed the owner of, as `owner path`.
    /// `chown` is a stand-in that writes down what it is given, as only root
    /// may run the real one.
    #[cfg(unix)]
    fn run_workdir(sh: &str, root: &std::path::Path, user: &str, dir: &str) -> (bool, Vec<String>) {
        use std::os::unix::fs::PermissionsExt;
        let (bin, log) = (root.join("bin"), root.join("chown.log"));
        std::fs::create_dir_all(&bin).unwrap();
        let chown = "#!/bin/sh\n[ \"$1 $2\" = '-h --' ] && echo \"$3 $4\" >> \"$CHOWN_LOG\"\n";
        std::fs::write(bin.join("chown"), chown).unwrap();
        std::fs::set_permissions(bin.join("chown"), PermissionsExt::from_mode(0o755)).unwrap();
        std::fs::write(&log, "").unwrap();
        let image = format!("{}/image/", root.display());
        let path = shell_quote(&format!("{image}{dir}"));
        let user = shell_quote(user);
        let p = planned(&format!("FROM a\nUSER {user}\nWORKDIR {path}\n"));
        let out = std::process::Command::new(sh)
            .args(["-c", last_run(&p)])
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("CHOWN_LOG", &log)
            .output()
            .unwrap();
        let log = std::fs::read_to_string(&log).unwrap();
        let owned = log.lines().map(|l| l.replace(&image, "")).collect();
        (out.status.success(), owned)
    }

    /// As in Docker, the directories a `WORKDIR` makes are those of the `USER`
    /// in force, and one the image has, such as `/etc`, keeps its owner.
    #[cfg(unix)]
    #[test]
    fn a_workdir_gives_the_directories_it_makes_to_the_user() {
        let shells = ["/bin/sh", "/bin/dash", "/bin/bash"];
        for sh in shells.iter().filter(|s| std::path::Path::new(s).exists()) {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().canonicalize().unwrap();
            let image = root.join("image");
            std::fs::create_dir_all(image.join("etc/sub")).unwrap();
            std::fs::write(image.join("etc/shadow"), "secret").unwrap();
            std::os::unix::fs::symlink("etc", image.join("conf")).unwrap();
            for (user, dir, made) in [
                ("app", "etc", vec![]),
                ("app", "etc/sub/..", vec![]),
                ("app", "conf", vec![]),
                ("app", "etc/a/b", vec!["app: etc/a", "app: etc/a/b"]),
                ("other", "etc/a/b", vec![]),
                ("app", "conf/linked", vec!["app: conf/linked"]),
                ("app", "etc/x/../y", vec!["app: etc/x", "app: etc/x/../y"]),
                ("1000", "etc/n", vec!["1000:1000 etc/n"]),
                ("app:staff", "etc/g", vec!["app:staff etc/g"]),
                ("root", "etc/r/s", vec![]),
                ("0", "etc/z", vec![]),
                // Nothing in a path or a user is for the shell to run.
                (
                    "u;false",
                    "it's/$(id) \"*\"",
                    vec!["u;false: it's", "u;false: it's/$(id) \"*\""],
                ),
            ] {
                let (ok, owned) = run_workdir(sh, &root, user, dir);
                assert!(ok && image.join(dir).is_dir(), "{sh}: {user} {dir}");
                assert_eq!(owned, made, "{sh}: {user} {dir}");
            }
            // A file in the way fails the build.
            for dir in ["etc/shadow", "etc/shadow/sub"] {
                let (ok, owned) = run_workdir(sh, &root, "app", dir);
                assert!(!ok && owned.is_empty(), "{sh}: {dir}: {owned:?}");
            }
        }
    }

    /// The steps are run by the `sh` of the image: every one there is here
    /// must hand the line, the variables and the directory to `SHELL`.
    #[cfg(unix)]
    #[test]
    fn a_run_works_in_its_shell() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        let text = |run: &str| {
            format!(
                "FROM a\nSHELL [\"/bin/bash\", \"-o\", \"pipefail\", \"-c\"]\nENV V=\"it's \\$x\"\nWORKDIR {}\nRUN {run}\n",
                dir.display()
            )
        };
        let shells = ["/bin/sh", "/bin/dash", "/bin/bash"];
        for sh in shells.iter().filter(|s| std::path::Path::new(s).exists()) {
            let run = |line: &str| {
                let p = planned(&text(line));
                let mut c = std::process::Command::new(sh);
                c.args(["-c", last_run(&p)]).output().unwrap()
            };
            let out = run("a=(1 \"$V\"); [[ $V == it* ]] && echo \"${a[1]}|$PWD\"");
            let want = format!("it's $x|{}\n", dir.display());
            assert_eq!(String::from_utf8_lossy(&out.stdout), want, "{sh}: {out:?}");
            // The failure a plain `sh` hides, and the build then goes on.
            assert!(!run("false | cat").status.success(), "{sh}");
        }
    }

    proptest! {
        #![proptest_config(cfg())]
        #[test]
        fn parse_never_panics(s in "\\PC{0,300}") {
            let _ = parse(&s).and_then(|d| plan(&d, &BTreeMap::new()));
        }

        /// Whatever the value, `Image.env` and `Image.workdir` give it back.
        #[test]
        fn shell_quoted_values_come_back_whole(v in "[ -~]{1,24}") {
            let q = shell_quote(&v);
            let p = planned(&format!("FROM a\nENV V={q}\nWORKDIR /{q}\n"));
            prop_assert_eq!(&p.env["V"], &v);
            prop_assert_eq!(p.workdir, Some(format!("/{v}")));
        }

        #[test]
        fn run_steps_keep_order(cmds in proptest::collection::vec("[a-z]{1,8}", 1..8)) {
            let mut t = String::from("FROM x\n");
            for c in &cmds { t.push_str(&format!("RUN {c}\n")); }
            let p = plan(&parse(&t).unwrap(), &BTreeMap::new()).unwrap();
            let got: Vec<String> = p.steps.iter().map(|s| match s { Step::Run(r) => r.clone(), _ => String::new() }).collect();
            prop_assert_eq!(got, cmds);
        }
    }
}
