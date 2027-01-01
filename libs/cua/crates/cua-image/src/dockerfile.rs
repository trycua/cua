//! Dockerfile parser: the one grammar every Cua build surface shares
//! (`cua build`, `Spaces.build`, the compat layers). Pure (no I/O), so it is
//! unit-tested, golden-tested against what the Modal and Daytona SDKs
//! generate, and fuzzed.
//!
//! A Dockerfile here is one stage: any `ARG` lines, one `FROM`, then the
//! instructions. Supported, following the Dockerfile reference: line
//! continuations, comments, the `escape` parser directive, `ARG` (before and
//! after `FROM`), `FROM [--platform=..] ref [AS name]`, `RUN` (shell and exec
//! form), `ENV`, `WORKDIR`, `USER`, `COPY` / `ADD` (`--chown`, `--chmod`;
//! local sources only), `CMD`, `ENTRYPOINT`, `SHELL`, `LABEL`, `MAINTAINER`,
//! `EXPOSE`, `VOLUME`, `STOPSIGNAL`, `HEALTHCHECK`, quoting, and `$VAR`,
//! `${VAR}`, `${VAR:-x}`, `${VAR:+x}` expansion ([`expand`]).
//!
//! What a Space cannot build is refused with the line and the instruction
//! named, never skipped: a second `FROM` (multi-stage), `COPY --from`,
//! `RUN --mount/--network/--security`, `ONBUILD`, heredocs, `ADD` of a URL or
//! git reference, and flags that change what is copied.

use std::borrow::Cow;
use std::collections::BTreeMap;

/// A parsed single-stage Dockerfile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dockerfile {
    /// `ARG` lines before `FROM` (they feed only the `FROM` line, and are
    /// not visible in the stage until it declares them again).
    pub global_args: Vec<ArgDecl>,
    /// The `FROM` line.
    pub from: FromStage,
    /// Line of the `FROM`.
    pub from_line: usize,
    /// Every instruction after `FROM`, in order, with its first line.
    pub instructions: Vec<Located>,
}

/// An instruction and the line it starts on (1-based).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Located {
    /// First physical line of the instruction.
    pub line: usize,
    /// The instruction.
    pub instr: Instr,
}

/// `FROM [--platform=p] reference [AS stage]`. The reference is as written
/// (it may hold `${ARG}`; see [`Dockerfile::from_reference`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FromStage {
    /// Image reference as written.
    pub reference: String,
    /// `--platform`, as written.
    pub platform: Option<String>,
    /// `AS name` (lowercased).
    pub stage: Option<String>,
}

/// One `ARG name[=default]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgDecl {
    /// Variable name.
    pub name: String,
    /// Default value, as written (unexpanded).
    pub default: Option<String>,
}

/// One instruction of the stage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Instr {
    /// `RUN`.
    Run(Exec),
    /// `ENV k=v ...` (values unexpanded).
    Env(Vec<(String, String)>),
    /// `ARG a b=c ...`.
    Arg(Vec<ArgDecl>),
    /// `WORKDIR path` (unexpanded).
    Workdir(String),
    /// `USER user[:group]` (unexpanded).
    User(String),
    /// `COPY` / `ADD`.
    Copy(CopyInstr),
    /// `CMD`.
    Cmd(Exec),
    /// `ENTRYPOINT`.
    Entrypoint(Exec),
    /// `SHELL ["exe", "param"]`.
    Shell(Vec<String>),
    /// `LABEL` / `MAINTAINER`.
    Label(Vec<(String, String)>),
    /// `EXPOSE port[/proto] ...`.
    Expose(Vec<String>),
    /// `VOLUME`.
    Volume(Vec<String>),
    /// `STOPSIGNAL`.
    StopSignal(String),
    /// `HEALTHCHECK ...` (the text after the keyword).
    Healthcheck(String),
}

impl Instr {
    /// The instruction's keyword, as Docker spells it.
    pub fn keyword(&self) -> &'static str {
        match self {
            Instr::Run(_) => "RUN",
            Instr::Env(_) => "ENV",
            Instr::Arg(_) => "ARG",
            Instr::Workdir(_) => "WORKDIR",
            Instr::User(_) => "USER",
            Instr::Copy(c) if c.add => "ADD",
            Instr::Copy(_) => "COPY",
            Instr::Cmd(_) => "CMD",
            Instr::Entrypoint(_) => "ENTRYPOINT",
            Instr::Shell(_) => "SHELL",
            Instr::Label(_) => "LABEL",
            Instr::Expose(_) => "EXPOSE",
            Instr::Volume(_) => "VOLUME",
            Instr::StopSignal(_) => "STOPSIGNAL",
            Instr::Healthcheck(_) => "HEALTHCHECK",
        }
    }
}

/// A command: a shell line or an argv.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Exec {
    /// Shell form (run by the stage's `SHELL`).
    Shell(String),
    /// Exec form (`["a", "b"]`).
    Argv(Vec<String>),
}

/// `COPY` / `ADD` sources and destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyInstr {
    /// `ADD` (a local tar archive is unpacked) rather than `COPY`.
    pub add: bool,
    /// `--chown`, unexpanded.
    pub chown: Option<String>,
    /// `--chmod`, as written.
    pub chmod: Option<String>,
    /// Source paths (relative to the build context), unexpanded.
    pub sources: Vec<String>,
    /// Destination, unexpanded.
    pub dest: String,
}

/// A refused or malformed Dockerfile, with the line.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Dockerfile line {line}: {message}")]
pub struct ParseError {
    /// 1-based line (0: the file as a whole).
    pub line: usize,
    /// What is wrong and, when refused, what to do instead.
    pub message: String,
}

fn err<T>(line: usize, message: impl Into<String>) -> Result<T, ParseError> {
    Err(ParseError {
        line,
        message: message.into(),
    })
}

/// Logical lines: continuations joined, comments and blanks dropped, with
/// the 1-based number of each one's first physical line. The `escape`
/// parser directive (`# escape=\``) is honoured.
pub fn logical_lines(text: &str) -> Vec<(usize, String)> {
    lines_and_escape(text).0
}

/// [`logical_lines`], and the escape character in force.
fn lines_and_escape(text: &str) -> (Vec<(usize, String)>, char) {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut start = 0usize;
    let mut escape = '\\';
    let mut directives_open = true;
    for (i, raw) in text.lines().enumerate() {
        let n = i + 1;
        let line = raw.trim_end_matches('\r');
        let trimmed = line.trim_start();
        // Parser directives: `# key=value` comments before anything else.
        if directives_open {
            let directive = trimmed
                .strip_prefix('#')
                .and_then(|d| d.split_once('='))
                .filter(|(k, _)| {
                    let k = k.trim();
                    !k.is_empty() && k.chars().all(|c| c.is_ascii_alphabetic())
                });
            match directive {
                Some((k, v)) => {
                    if k.trim().eq_ignore_ascii_case("escape")
                        && let Some(c) = v.trim().chars().next()
                        && matches!(c, '\\' | '`')
                    {
                        escape = c;
                    }
                    continue;
                }
                None => directives_open = false,
            }
        }
        if trimmed.starts_with('#') {
            continue; // a comment line, even inside a continuation
        }
        if trimmed.is_empty() {
            continue; // blank lines end nothing, even inside a continuation
        }
        if cur.is_empty() {
            start = n;
        }
        let body = line.trim_end();
        if let Some(head) = body.strip_suffix(escape) {
            cur.push_str(head);
            continue;
        }
        cur.push_str(line);
        out.push((start, std::mem::take(&mut cur)));
    }
    if !cur.trim().is_empty() {
        out.push((start, cur));
    }
    (out, escape)
}

/// Splits a word list on unquoted whitespace, removing quotes and
/// backslash escapes.
pub fn words(s: &str) -> Result<Vec<String>, String> {
    unquote(s, '\\', true, |cur, _| cur.push('$'))
}

/// [`words`] still to be expanded: a dollar that quotes or an `escape` made
/// literal stays escaped, so that [`expand`] keeps it.
fn unexpanded_words(s: &str, escape: char) -> Result<Vec<String>, String> {
    unquote(s, escape, true, unexpanded_dollar)
}

/// All of `s` as one of [`unexpanded_words`]: spaces do not end it.
fn unexpanded_word(s: &str, escape: char) -> Result<String, String> {
    Ok(unquote(s, escape, false, unexpanded_dollar)?.concat())
}

fn unexpanded_dollar(cur: &mut String, literal: bool) {
    // Backslashes before a dollar are escapes to `expand`.
    let before = cur.len() - cur.trim_end_matches('\\').len();
    cur.extend(std::iter::repeat_n('\\', before + usize::from(literal)));
    cur.push('$');
}

/// `s` without its quotes and escapes: its words, or (not `split`) all of it
/// as one. `dollar` adds each `$` to its word, told whether it is literal
/// (quoted or escaped).
fn unquote(
    s: &str,
    escape: char,
    split: bool,
    dollar: impl Fn(&mut String, bool),
) -> Result<Vec<String>, String> {
    let add = |cur: &mut String, c: char, literal: bool| match c {
        '$' => dollar(cur, literal),
        c => cur.push(c),
    };
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut have = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            c if split && c.is_whitespace() => {
                if have {
                    out.push(std::mem::take(&mut cur));
                    have = false;
                }
            }
            '\'' => {
                have = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => add(&mut cur, c, true),
                        None => return Err("unterminated single quote".into()),
                    }
                }
            }
            '"' => {
                have = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some(c) if c == escape => match chars.peek() {
                            Some(&n) if n == escape || matches!(n, '"' | '$' | '`') => {
                                add(&mut cur, n, true);
                                chars.next();
                            }
                            _ => cur.push(escape),
                        },
                        Some(c) => add(&mut cur, c, false),
                        None => return Err("unterminated double quote".into()),
                    }
                }
            }
            c if c == escape => {
                have = true;
                match chars.next() {
                    Some(n) => add(&mut cur, n, true),
                    None => cur.push(escape),
                }
            }
            c => {
                have = true;
                add(&mut cur, c, false);
            }
        }
    }
    if have {
        out.push(cur);
    }
    Ok(out)
}

/// Quotes `s` as one POSIX shell word.
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-./=:,@%+".contains(c))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// `v` as (part of) a word of an instruction that Docker reads back as `v`:
/// it expands `$name` and takes quotes and backslashes out of what it reads.
pub(crate) fn escape_word(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for c in v.chars() {
        if matches!(c, '\\' | '$' | '"' | '\'') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// `v` in the double quotes that keep its spaces, as [`escape_word`].
pub(crate) fn quote_word(v: &str) -> String {
    let mut out = String::from('"');
    for c in v.chars() {
        match c {
            '\\' | '$' | '"' => out.extend(['\\', c]),
            // An instruction is one line.
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A JSON array of strings (the exec form), if `s` is one.
fn json_argv(s: &str) -> Option<Vec<String>> {
    let t = s.trim();
    if !t.starts_with('[') {
        return None;
    }
    serde_json::from_str::<Vec<String>>(t).ok()
}

fn exec(s: &str) -> Exec {
    match json_argv(s) {
        Some(v) => Exec::Argv(v),
        None => Exec::Shell(s.trim().to_string()),
    }
}

/// A flag's name and its value.
type Flag = (String, String);

/// Leading `--flag=value` / `--flag` words, and what follows them. Quotes and
/// escapes are taken out before the flag is read, so they do not make a
/// dollar in it literal.
fn flags(rest: &str, escape: char) -> Result<(Vec<Flag>, &str), String> {
    let mut fl = Vec::new();
    let mut s = rest.trim_start();
    while s.starts_with("--") && s.as_bytes().get(2).is_some_and(u8::is_ascii_alphabetic) {
        let end = word_end(s, escape);
        let tok = unquote(&s[2..end], escape, false, |cur, _| cur.push('$'))?.concat();
        let (k, v) = tok.split_once('=').unwrap_or((&tok, ""));
        fl.push((k.to_ascii_lowercase(), v.to_string()));
        s = s[end..].trim_start();
    }
    Ok((fl, s))
}

/// Where the first word of `s` ends: at whitespace neither quoted nor escaped.
fn word_end(s: &str, escape: char) -> usize {
    let mut quote = None;
    let mut chars = s.char_indices();
    while let Some((i, c)) = chars.next() {
        match quote {
            None if c.is_whitespace() => return i,
            None if matches!(c, '"' | '\'') => quote = Some(c),
            Some(q) if c == q => quote = None,
            // Single quotes hold the escape character as it is.
            _ if c == escape && quote != Some('\'') => {
                chars.next();
            }
            _ => {}
        }
    }
    s.len()
}

/// `KEY=value KEY2="v 2"` or the legacy `KEY value with spaces`.
fn key_values(
    line: usize,
    rest: &str,
    escape: char,
    what: &str,
) -> Result<Vec<(String, String)>, ParseError> {
    let ws = unexpanded_words(rest, escape).or_else(|m| err(line, m))?;
    if ws.is_empty() {
        return err(line, format!("{what} needs a name and a value"));
    }
    if !ws[0].contains('=') {
        // `ENV KEY some value`
        let (k, v) = rest
            .trim_start()
            .split_once(char::is_whitespace)
            .ok_or_else(|| ParseError {
                line,
                message: format!("{what} {} needs a value", ws[0]),
            })?;
        let v = unexpanded_word(v.trim_start(), escape).or_else(|m| err(line, m))?;
        return Ok(vec![(k.to_string(), v)]);
    }
    ws.into_iter()
        .map(|w| match w.split_once('=') {
            // Only values are expanded: a name is as it reads.
            Some((k, v)) if !k.is_empty() => Ok((k.replace("\\$", "$"), v.to_string())),
            _ => err(line, format!("{what}: expected KEY=value, got {w:?}")),
        })
        .collect()
}

fn arg_decls(line: usize, rest: &str, escape: char) -> Result<Vec<ArgDecl>, ParseError> {
    let ws = unexpanded_words(rest, escape).or_else(|m| err(line, m))?;
    if ws.is_empty() {
        return err(line, "ARG needs a name");
    }
    ws.into_iter()
        .map(|w| match w.split_once('=') {
            Some(("", _)) => err(line, format!("ARG: expected NAME[=default], got {w:?}")),
            Some((k, v)) => Ok(ArgDecl {
                name: k.to_string(),
                default: Some(v.to_string()),
            }),
            None => Ok(ArgDecl {
                name: w,
                default: None,
            }),
        })
        .collect()
}

/// Whether a word of `rest` opens a heredoc (`<<EOF`, `<<-EOF`, `3<<"EOF"`).
/// `1<<2`, `<<<` (a here-string) and a `<<` in quotes do not.
fn has_heredoc(mut rest: &str, escape: char) -> bool {
    while !rest.is_empty() {
        let (word, tail) = rest.split_at(word_end(rest, escape));
        let fd = word.trim_start_matches(|c: char| c.is_ascii_digit());
        if let Some(name) = fd.strip_prefix("<<")
            && name
                .trim_start_matches('-')
                .starts_with(|c: char| c.is_ascii_alphabetic() || matches!(c, '_' | '"' | '\''))
        {
            return true;
        }
        rest = tail.trim_start();
    }
    false
}

const COPY_FLAGS_IGNORED: &[&str] = &["link"];

/// Parses Dockerfile text.
pub fn parse(text: &str) -> Result<Dockerfile, ParseError> {
    let mut global_args = Vec::new();
    let mut from: Option<(FromStage, usize)> = None;
    let mut instructions = Vec::new();
    let (lines, escape) = lines_and_escape(text);
    for (n, line) in lines {
        let line = line.trim();
        let (kw, rest) = line
            .split_once(char::is_whitespace)
            .map_or((line, ""), |(a, b)| (a, b.trim_start()));
        let kw_up = kw.to_ascii_uppercase();
        if matches!(kw_up.as_str(), "RUN" | "COPY" | "ADD") && has_heredoc(rest, escape) {
            return err(
                n,
                format!(
                    "{kw_up} with a heredoc is not supported; put the script in a file and COPY it, or join the commands with &&"
                ),
            );
        }
        if kw_up == "FROM" {
            if let Some((_, first)) = &from {
                return err(
                    n,
                    format!(
                        "a second FROM (line {first} was the first) makes a multi-stage build, which is not supported; build one stage and COPY its results in a separate build"
                    ),
                );
            }
            let (fl, body) = flags(rest, escape).or_else(|m| err(n, m))?;
            for (k, _) in &fl {
                if k != "platform" {
                    return err(n, format!("FROM --{k} is not supported"));
                }
            }
            let ws = words(body).or_else(|m| err(n, m))?;
            let platform = fl
                .into_iter()
                .find(|(k, _)| k == "platform")
                .map(|(_, v)| v);
            let f = match ws.as_slice() {
                [r] => FromStage {
                    reference: r.clone(),
                    stage: None,
                    platform,
                },
                [r, a, name] if a.eq_ignore_ascii_case("as") => FromStage {
                    reference: r.clone(),
                    stage: Some(name.to_ascii_lowercase()),
                    platform,
                },
                _ => return err(n, "FROM needs an image: FROM <image> [AS <name>]"),
            };
            from = Some((f, n));
            continue;
        }
        if kw_up == "ARG" && from.is_none() {
            global_args.extend(arg_decls(n, rest, escape)?);
            continue;
        }
        if from.is_none() {
            return err(
                n,
                format!(
                    "{kw_up} before FROM; a Dockerfile starts with FROM (only ARG may come first)"
                ),
            );
        }
        let instr = match kw_up.as_str() {
            "RUN" => {
                let (fl, body) = flags(rest, escape).or_else(|m| err(n, m))?;
                if let Some((k, _)) = fl
                    .iter()
                    .find(|(k, _)| matches!(k.as_str(), "mount" | "network" | "security"))
                {
                    return err(
                        n,
                        format!("RUN --{k} is a BuildKit feature and is not supported"),
                    );
                }
                if let Some((k, _)) = fl.first() {
                    return err(n, format!("RUN --{k} is not supported"));
                }
                if body.is_empty() {
                    return err(n, "RUN needs a command");
                }
                Instr::Run(exec(body))
            }
            "ENV" => Instr::Env(key_values(n, rest, escape, "ENV")?),
            "LABEL" => Instr::Label(key_values(n, rest, escape, "LABEL")?),
            "ARG" => Instr::Arg(arg_decls(n, rest, escape)?),
            "WORKDIR" => {
                if rest.is_empty() {
                    return err(n, "WORKDIR needs a path");
                }
                Instr::Workdir(unexpanded_word(rest, escape).or_else(|m| err(n, m))?)
            }
            "USER" => {
                if rest.is_empty() {
                    return err(n, "USER needs a user");
                }
                Instr::User(unexpanded_word(rest, escape).or_else(|m| err(n, m))?)
            }
            "COPY" | "ADD" => {
                let (fl, body) = flags(rest, escape).or_else(|m| err(n, m))?;
                let mut c = CopyInstr {
                    add: kw_up == "ADD",
                    chown: None,
                    chmod: None,
                    sources: Vec::new(),
                    dest: String::new(),
                };
                for (k, v) in fl {
                    match k.as_str() {
                        "from" => {
                            return err(
                                n,
                                format!(
                                    "{kw_up} --from={v} copies from another stage or image, which needs a multi-stage build; this build has one stage"
                                ),
                            );
                        }
                        "chown" => c.chown = Some(v),
                        "chmod" => c.chmod = Some(v),
                        k if COPY_FLAGS_IGNORED.contains(&k) => {}
                        other => {
                            return err(n, format!("{kw_up} --{other} is not supported"));
                        }
                    }
                }
                let mut ws = match json_argv(body) {
                    Some(v) => v,
                    None => unexpanded_words(body, escape).or_else(|m| err(n, m))?,
                };
                if ws.len() < 2 {
                    return err(n, format!("{kw_up} needs a source and a destination"));
                }
                c.dest = ws.pop().expect("len >= 2");
                if let Some(s) = ws.iter().find(|s| {
                    s.contains("://")
                        || s.starts_with("git@")
                        || s.ends_with(".git#")
                        || s.contains(".git#")
                }) {
                    return err(
                        n,
                        format!(
                            "{kw_up} of {s:?} fetches from the network; only files of the build context can be copied (download in a RUN instead)"
                        ),
                    );
                }
                c.sources = ws;
                Instr::Copy(c)
            }
            "CMD" => Instr::Cmd(exec(rest)),
            "ENTRYPOINT" => Instr::Entrypoint(exec(rest)),
            "SHELL" => match json_argv(rest) {
                Some(v) if !v.is_empty() => Instr::Shell(v),
                _ => return err(n, "SHELL needs a JSON array: SHELL [\"/bin/bash\", \"-c\"]"),
            },
            "EXPOSE" => Instr::Expose(unexpanded_words(rest, escape).or_else(|m| err(n, m))?),
            "VOLUME" => Instr::Volume(match json_argv(rest) {
                Some(v) => v,
                None => unexpanded_words(rest, escape).or_else(|m| err(n, m))?,
            }),
            "STOPSIGNAL" => {
                Instr::StopSignal(unexpanded_word(rest, escape).or_else(|m| err(n, m))?)
            }
            "HEALTHCHECK" => Instr::Healthcheck(rest.to_string()),
            "MAINTAINER" => Instr::Label(vec![("maintainer".into(), rest.to_string())]),
            "ONBUILD" => {
                return err(
                    n,
                    "ONBUILD is not supported (it sets triggers for images built FROM this one)",
                );
            }
            other => return err(n, format!("unknown instruction {other}")),
        };
        instructions.push(Located { line: n, instr });
    }
    let Some((from, from_line)) = from else {
        return err(0, "no FROM: a Dockerfile starts with FROM <image>");
    };
    Ok(Dockerfile {
        global_args,
        from,
        from_line,
        instructions,
    })
}

impl Dockerfile {
    /// The `FROM` reference with the global `ARG`s expanded: `args` (build
    /// arguments) win over the defaults the `ARG` lines declare.
    pub fn from_reference(&self, args: &BTreeMap<String, String>) -> String {
        let mut scope = BTreeMap::new();
        for a in &self.global_args {
            let v = args
                .get(&a.name)
                .cloned()
                .or_else(|| a.default.as_ref().map(|d| expand(d, &scope)));
            if let Some(v) = v {
                scope.insert(a.name.clone(), v);
            }
        }
        expand(&self.from.reference, &scope)
    }
}

/// How deep `${A:-${B:-...}}` may nest. Each level is a call: a file that
/// nests without end would end the process.
const MAX_NESTING: usize = 32;

/// The most a value may grow to by what is substituted into it: the longest
/// argument or environment variable a Linux program can be started with.
/// Values are built from earlier ones, so without a limit each line of a file
/// can double them.
const MAX_EXPANDED: usize = 128 << 10;

/// Expands `$VAR`, `${VAR}`, `${VAR:-d}`, `${VAR-d}`, `${VAR:+a}`,
/// `${VAR+a}` against `env`; `\$` is a literal dollar, and `\\` before a
/// dollar a literal backslash. Unset variables
/// expand to nothing. What nests deeper than [`MAX_NESTING`], or would make the
/// result longer than [`MAX_EXPANDED`], stays as it is.
pub fn expand(s: &str, env: &BTreeMap<String, String>) -> String {
    expand_nested(s, env, 0)
}

fn expand_nested(s: &str, env: &BTreeMap<String, String>, depth: usize) -> String {
    if depth > MAX_NESTING {
        return s.to_string();
    }
    let cs: Vec<char> = s.chars().collect();
    // What the file itself spells out is as long as it is.
    let longest = MAX_EXPANDED.max(s.len());
    let mut out = String::new();
    let mut i = 0;
    while i < cs.len() {
        let start = i;
        let mut value = Cow::Borrowed("");
        match cs[i] {
            '\\' => {
                let run = cs[i..].iter().take_while(|c| **c == '\\').count();
                i += run;
                let dollar = cs.get(i) == Some(&'$');
                let kept = if dollar { run / 2 } else { run };
                out.extend(std::iter::repeat_n('\\', kept));
                if dollar && run % 2 == 1 {
                    out.push('$');
                    i += 1;
                }
            }
            '$' if i + 1 < cs.len() && cs[i + 1] == '{' => {
                // The matching brace (a default may hold `${...}` itself).
                let mut open = 1usize;
                let close = cs[i + 2..].iter().position(|&c| {
                    match c {
                        '{' => open += 1,
                        '}' => open -= 1,
                        _ => {}
                    }
                    open == 0
                });
                let Some(close) = close else {
                    out.push('$');
                    i += 1;
                    continue;
                };
                let body: String = cs[i + 2..i + 2 + close].iter().collect();
                i += close + 3;
                let (name, op) = match body.find([':', '-', '+']) {
                    Some(p) => (&body[..p], &body[p..]),
                    None => (body.as_str(), ""),
                };
                let val = env.get(name);
                let (colon, rest) = match op.strip_prefix(':') {
                    Some(r) => (true, r),
                    None => (false, op),
                };
                let set = |v: Option<&String>| match v {
                    Some(v) => !colon || !v.is_empty(),
                    None => false,
                };
                let as_set = Cow::Borrowed(val.map_or("", String::as_str));
                value = if let Some(d) = rest.strip_prefix('-') {
                    if set(val) {
                        as_set
                    } else {
                        Cow::Owned(expand_nested(d, env, depth + 1))
                    }
                } else if let Some(a) = rest.strip_prefix('+') {
                    if set(val) {
                        Cow::Owned(expand_nested(a, env, depth + 1))
                    } else {
                        value
                    }
                } else {
                    as_set
                };
            }
            '$' if i + 1 < cs.len() && (cs[i + 1].is_ascii_alphabetic() || cs[i + 1] == '_') => {
                let mut j = i + 1;
                while j < cs.len() && (cs[j].is_ascii_alphanumeric() || cs[j] == '_') {
                    j += 1;
                }
                let name: String = cs[i + 1..j].iter().collect();
                if let Some(v) = env.get(&name) {
                    value = Cow::Borrowed(v);
                }
                i = j;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
        if out.len() + value.len() > longest && !value.is_empty() {
            out.extend(&cs[start..i]);
        } else {
            out.push_str(&value);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn instrs(t: &str) -> Vec<Instr> {
        parse(t)
            .unwrap()
            .instructions
            .into_iter()
            .map(|l| l.instr)
            .collect()
    }

    /// Nor may a few lines, each twice the one before, take all its memory.
    #[test]
    fn values_that_double_stay_small() {
        let mut e = env(&[("V", "0123456789abcdef")]);
        for _ in 0..24 {
            for twice in ["$V${V}", "${V:-x}${V:+$V}"] {
                let v = expand(twice, &e);
                // What is left as written still takes its own few bytes.
                let most = MAX_EXPANDED + twice.len();
                assert!(v.len() <= most, "{} bytes", v.len());
                e.insert("V".into(), v);
            }
        }
        // What the file itself says is kept, however long.
        let long = "x".repeat(MAX_EXPANDED + 1);
        assert_eq!(expand(&long, &e), long);
        assert_eq!(expand(&format!("${{A:-{long}}}"), &e), long);
        // The doubled value was left as it was written once it was too long.
        let full = env(&[("V", &long[1..])]);
        assert_eq!(expand("$V", &full), long[1..]);
        assert_eq!(expand("$V-${V}", &full), format!("{}-${{V}}", &long[1..]));
    }

    /// A file from an API caller must not overflow the stack of the daemon.
    #[test]
    fn defaults_nested_without_end_do_not_end_the_process() {
        let nested = |n: usize| format!("{}x{}", "${A:-".repeat(n), "}".repeat(n));
        assert_eq!(expand(&nested(MAX_NESTING), &env(&[])), "x");
        let deep = expand(&nested(20_000), &env(&[]));
        assert!(deep.starts_with("${A:-") && deep.ends_with('}'));
    }

    fn refused(t: &str) -> ParseError {
        parse(t).expect_err(t)
    }

    #[test]
    fn parses_the_lines_modal_generates() {
        // Image.debian_slim("3.12").apt_install(...).run_commands(...)
        let d = parse(
            "FROM python:3.12-slim-bookworm\nRUN apt-get update\nRUN apt-get install -y gcc gfortran build-essential\nRUN echo 'debconf debconf/frontend select Noninteractive' | debconf-set-selections\nCMD [\"sleep\", \"172800\"]",
        )
        .unwrap();
        assert_eq!(d.from.reference, "python:3.12-slim-bookworm");
        assert_eq!(d.from_line, 1);
        assert_eq!(
            d.instructions[0],
            Located {
                line: 2,
                instr: Instr::Run(Exec::Shell("apt-get update".into()))
            }
        );
        assert_eq!(
            d.instructions[3].instr,
            Instr::Cmd(Exec::Argv(vec!["sleep".into(), "172800".into()]))
        );
    }

    #[test]
    fn parses_the_lines_daytona_generates() {
        // Image.debian_slim("3.12").pip_install("numpy").env(..).workdir(..)
        let t = "FROM python:3.12-slim-bookworm\nRUN python -m pip install numpy\nENV A='b c'\nWORKDIR /w\nCOPY home/u/f.txt /w/f.txt\nENTRYPOINT [\"sleep\", \"infinity\"]\n";
        let p = instrs(t);
        assert_eq!(p.len(), 5);
        assert_eq!(p[1], Instr::Env(vec![("A".into(), "b c".into())]));
        assert_eq!(p[2], Instr::Workdir("/w".into()));
        let Instr::Copy(c) = &p[3] else { panic!() };
        assert_eq!(c.sources, ["home/u/f.txt"]);
        assert_eq!(c.dest, "/w/f.txt");
        assert_eq!(
            p[4],
            Instr::Entrypoint(Exec::Argv(vec!["sleep".into(), "infinity".into()]))
        );
    }

    #[test]
    fn joins_continuations_and_skips_comments() {
        let d = parse(
            "# syntax=docker/dockerfile:1\nFROM a\n# note\nRUN a \\\n  # inner comment\n\n  && b\n\nENV X=1",
        )
        .unwrap();
        assert_eq!(d.instructions.len(), 2);
        assert_eq!(
            d.instructions[0].instr,
            Instr::Run(Exec::Shell("a   && b".into()))
        );
        assert_eq!(d.instructions[0].line, 4);
        assert_eq!(d.instructions[1].line, 9);
    }

    #[test]
    fn trailing_whitespace_after_the_escape_still_continues() {
        assert_eq!(
            instrs("FROM a\nRUN a \\  \n b"),
            vec![Instr::Run(Exec::Shell("a  b".into()))]
        );
    }

    #[test]
    fn escape_directive_changes_the_continuation_character() {
        let d = parse("# escape=`\nFROM a\nRUN echo a `\n b \\\nENV X=1").unwrap();
        assert_eq!(d.instructions.len(), 2);
        assert_eq!(
            d.instructions[0].instr,
            Instr::Run(Exec::Shell("echo a  b \\".into()))
        );
    }

    #[test]
    fn env_forms() {
        assert_eq!(
            instrs("FROM a\nENV A=1 B=\"two words\" C=x\\ y"),
            vec![Instr::Env(vec![
                ("A".into(), "1".into()),
                ("B".into(), "two words".into()),
                ("C".into(), "x y".into())
            ])]
        );
        assert_eq!(
            instrs("FROM a\nENV MSG hello world"),
            vec![Instr::Env(vec![("MSG".into(), "hello world".into())])]
        );
        // All that follows the name is the value, its spaces too.
        assert_eq!(
            instrs("FROM a\nENV MSG  hello  \"big  world\""),
            vec![Instr::Env(vec![("MSG".into(), "hello  big  world".into())])]
        );
    }

    #[test]
    fn arg_before_and_after_from() {
        let d = parse("ARG V=3.12 BASE\nFROM python:${V}\nARG X\nARG Y=2 Z=3").unwrap();
        assert_eq!(d.global_args.len(), 2);
        assert_eq!(d.global_args[0].default.as_deref(), Some("3.12"));
        assert_eq!(d.global_args[1].default, None);
        assert_eq!(d.from_reference(&BTreeMap::new()), "python:3.12");
        assert_eq!(d.from_reference(&env(&[("V", "3.9")])), "python:3.9");
        assert_eq!(d.instructions.len(), 2);
        let Instr::Arg(a) = &d.instructions[1].instr else {
            panic!()
        };
        assert_eq!(a.len(), 2);
    }

    #[test]
    fn from_flags_and_stage() {
        let d = parse("FROM --platform=linux/amd64 golang:1.22 AS Build").unwrap();
        assert_eq!(d.from.platform.as_deref(), Some("linux/amd64"));
        assert_eq!(d.from.stage.as_deref(), Some("build"));
    }

    #[test]
    fn copy_flags_and_json_form() {
        let p = instrs("FROM a\nCOPY --chown=1:2 --chmod=755 /a /b /dst/\nADD [\"x y\", \"/z\"]");
        let Instr::Copy(c) = &p[0] else { panic!() };
        assert_eq!(c.chown.as_deref(), Some("1:2"));
        assert_eq!(c.chmod.as_deref(), Some("755"));
        assert_eq!(c.sources, ["/a", "/b"]);
        assert_eq!(c.dest, "/dst/");
        let Instr::Copy(a) = &p[1] else { panic!() };
        assert!(a.add);
        assert_eq!(a.sources, ["x y"]);
        assert_eq!(p[1].keyword(), "ADD");
    }

    #[test]
    fn exec_and_shell_forms() {
        let p = instrs(
            "FROM a\nRUN [\"echo\", \"a b\"]\nRUN echo [not json\nSHELL [\"/bin/bash\", \"-c\"]",
        );
        assert_eq!(
            p[0],
            Instr::Run(Exec::Argv(vec!["echo".into(), "a b".into()]))
        );
        assert_eq!(p[1], Instr::Run(Exec::Shell("echo [not json".into())));
        assert_eq!(p[2], Instr::Shell(vec!["/bin/bash".into(), "-c".into()]));
    }

    #[test]
    fn metadata_instructions() {
        let p = instrs(
            "FROM a\nLABEL a=1 b=\"x y\"\nMAINTAINER me <me@x>\nEXPOSE 80 443/tcp\nVOLUME [\"/a\", \"/b\"]\nVOLUME /c /d\nSTOPSIGNAL SIGTERM\nHEALTHCHECK CMD true\nUSER app:app\nWORKDIR $HOME/x",
        );
        assert_eq!(p.len(), 9);
        assert_eq!(p[2], Instr::Expose(vec!["80".into(), "443/tcp".into()]));
        assert_eq!(p[3], Instr::Volume(vec!["/a".into(), "/b".into()]));
        assert_eq!(p[4], Instr::Volume(vec!["/c".into(), "/d".into()]));
        assert_eq!(p[7], Instr::User("app:app".into()));
    }

    #[test]
    fn refuses_what_it_cannot_build_and_names_the_line() {
        let cases: &[(&str, usize, &str)] = &[
            ("FROM a\nFROM b", 2, "multi-stage"),
            ("FROM a\nRUN x\nCOPY --from=b /x /y", 3, "multi-stage"),
            ("FROM a\nONBUILD RUN x", 2, "ONBUILD"),
            (
                "FROM a\nRUN --mount=type=cache,target=/x pip install a",
                2,
                "BuildKit",
            ),
            ("FROM a\nRUN --network=none x", 2, "--network"),
            ("FROM a\nRUN cat <<EOF\nhi\nEOF", 2, "heredoc"),
            ("FROM a\nCOPY <<-EOT /x\nhi\nEOT", 2, "heredoc"),
            ("FROM a\nADD http://x/y /z", 2, "network"),
            ("FROM a\nADD git@github.com:a/b.git /z", 2, "network"),
            ("FROM a\nADD https://x/a.tar.gz /z", 2, "network"),
            ("FROM a\nCOPY --parents a /b", 2, "--parents"),
            ("FROM a\nBOGUS x", 2, "unknown instruction"),
            ("RUN x", 1, "before FROM"),
            ("", 0, "no FROM"),
            ("FROM", 1, "FROM needs"),
            ("FROM a\nCOPY a", 2, "needs a source"),
            ("FROM a\nENV A", 2, "needs a value"),
            ("FROM a\nSHELL /bin/bash", 2, "JSON array"),
            ("FROM a\nENV A='x", 2, "unterminated"),
        ];
        for (text, line, why) in cases {
            let e = refused(text);
            assert_eq!(e.line, *line, "{text:?}: {e}");
            assert!(e.message.contains(why), "{text:?}: {e}");
        }
    }

    #[test]
    fn shell_arithmetic_and_here_strings_are_not_heredocs() {
        assert!(parse("FROM a\nRUN echo $((1<<2))").is_ok());
        assert!(parse("FROM a\nRUN cat <<< hello").is_ok());
        assert!(parse("FROM a\nRUN x << 3").is_ok());
        assert!(parse("FROM a\nRUN echo $((1<<N))").is_ok());
        assert!(parse("FROM a\nRUN python -c 'print(1 <<n)'").is_ok());
        for opens in [
            "cat <<EOF",
            "cat > /x <<-'EOF'",
            "3<<EOF cat",
            "'a b' <<\"E F\"",
        ] {
            let e = refused(&format!("FROM a\nRUN {opens}\nhi\nEOF"));
            assert!(e.message.contains("heredoc"), "{opens}: {e}");
        }
    }

    #[test]
    fn expansion_matches_the_reference() {
        let e = env(&[("A", "1"), ("EMPTY", "")]);
        assert_eq!(
            expand(
                "$A-${A}-${B:-d}-${EMPTY:-d}-${EMPTY-d}-${A:+alt}-${B:+alt}x",
                &e
            ),
            "1-1-d-d--alt-x"
        );
        assert_eq!(expand("\\$A $UNSET end", &e), "$A  end");
        assert_eq!(expand("${A", &e), "${A");
        assert_eq!(expand("price $5", &e), "price $5");
        assert_eq!(expand("${B:-${A}}", &e), "1");
    }

    /// `:+` and `+` give the word when the name is set, `-` gives its default
    /// only when it is not: a name set to nothing is set.
    #[test]
    fn expansion_tells_an_empty_name_from_an_unset_one() {
        let e = env(&[("A", "1"), ("EMPTY", "")]);
        for (word, value) in [
            ("${A:+x}", "x"),
            ("${A+x}", "x"),
            ("${A-x}", "1"),
            ("${EMPTY:+x}", ""),
            ("${EMPTY+x}", "x"),
            ("${EMPTY:-x}", "x"),
            ("${EMPTY-x}", ""),
            ("${UNSET:+x}", ""),
            ("${UNSET+x}", ""),
            ("${UNSET-x}", "x"),
            ("${UNSET-a:-b}", "a:-b"),
        ] {
            assert_eq!(expand(word, &e), value, "{word}");
        }
    }

    /// Docker expands `$VAR` in double quotes and bare words only: one in
    /// single quotes or after a backslash is text (a password, a regex).
    #[test]
    fn a_quoted_or_escaped_dollar_is_not_a_variable() {
        let sc = env(&[("b", "B"), ("HOME", "/root")]);
        for (word, want) in [
            ("'a$b'", "a$b"),
            ("'${HOME}'", "${HOME}"),
            ("\\$HOME", "$HOME"),
            ("\"\\$HOME\"", "$HOME"),
            ("\"$HOME\"", "/root"),
            ("a$b'$b'", "aB$b"),
            ("'\\$b'", "\\$b"),
            ("\"\\\\$b\"", "\\B"),
            ("'C:\\dir'", "C:\\dir"),
        ] {
            let p = instrs(&format!(
                "FROM a\nENV X={word}\nENV X {word}\nARG X={word}\nLABEL X={word}\nCOPY {word} /x\nVOLUME {word}"
            ));
            for i in &p {
                let raw = match i {
                    Instr::Env(kv) | Instr::Label(kv) => kv[0].1.clone(),
                    Instr::Arg(a) => a[0].default.clone().unwrap(),
                    Instr::Copy(c) => c.sources[0].clone(),
                    Instr::Volume(v) => v[0].clone(),
                    other => panic!("{other:?}"),
                };
                assert_eq!(expand(&raw, &sc), want, "{} of {word}", i.keyword());
            }
        }
    }

    /// `WORKDIR`, `USER` and `STOPSIGNAL` take all that follows as one word:
    /// its quotes and escapes come out as they do in `ENV`, its spaces stay.
    #[test]
    fn a_value_that_is_the_whole_line_is_read_as_one_word() {
        let sc = env(&[("b", "B"), ("HOME", "/root")]);
        for (word, want) in [
            ("/app", "/app"),
            ("\"/my app\"", "/my app"),
            ("'/my app'", "/my app"),
            ("/my\\ app", "/my app"),
            ("/my  app", "/my  app"),
            ("\"/srv/$b\"", "/srv/B"),
            ("\"${HOME}\"/x", "/root/x"),
            ("'/srv/$b'", "/srv/$b"),
            ("\\$b", "$b"),
            ("\"${NONE:-a b}\"", "a b"),
        ] {
            for i in instrs(&format!(
                "FROM a\nWORKDIR {word}\nUSER {word}\nSTOPSIGNAL {word}"
            )) {
                let (Instr::Workdir(raw) | Instr::User(raw) | Instr::StopSignal(raw)) = &i else {
                    panic!("{i:?}")
                };
                assert_eq!(expand(raw, &sc), want, "{} of {word}", i.keyword());
            }
        }
        for kw in ["WORKDIR", "USER", "STOPSIGNAL"] {
            let e = refused(&format!("FROM a\n{kw} \"/app"));
            assert_eq!(e.line, 2, "{e}");
            assert!(e.message.contains("unterminated double quote"), "{e}");
        }
    }

    /// Docker takes the quotes out of a flag before it reads the flag, so
    /// they neither end up in the value nor let a space end it.
    #[test]
    fn quotes_are_not_part_of_a_flag() {
        let sc = env(&[("APP", "app")]);
        for (flag, want) in [
            ("--chown=\"app:app\"", "app:app"),
            ("--chown='app:app'", "app:app"),
            ("--chown=\"$APP:${APP}\"", "app:app"),
            ("--chown=$APP:\"$APP\"", "app:app"),
            ("--chown=\"${NONE:-a b}\"", "a b"),
        ] {
            let p = instrs(&format!("FROM a\nCOPY {flag} --chmod=\"755\" \"x y\" /z"));
            let Instr::Copy(c) = &p[0] else { panic!() };
            assert_eq!(expand(c.chown.as_deref().unwrap(), &sc), want, "{flag}");
            assert_eq!(c.chmod.as_deref(), Some("755"));
            assert_eq!(
                (c.sources.as_slice(), c.dest.as_str()),
                (&["x y".to_string()][..], "/z")
            );
        }
        let d = parse("FROM --platform=\"linux/amd64\" a").unwrap();
        assert_eq!(d.from.platform.as_deref(), Some("linux/amd64"));
        let e = refused("FROM a\nCOPY --chown=\"app /a /b");
        assert!(e.message.contains("unterminated double quote"), "{e}");
    }

    /// The `escape` directive names the character that escapes in a word as
    /// well, so that a Windows path keeps its backslashes.
    #[test]
    fn escape_directive_changes_the_escape_in_words() {
        let sc = env(&[("b", "B")]);
        for (word, want) in [
            ("C:\\app", "C:\\app"),
            ("\"C:\\my app\"", "C:\\my app"),
            ("C:\\$b", "C:\\B"),
            ("C:\\`$b", "C:\\$b"),
            ("C:\\my` app", "C:\\my app"),
        ] {
            let p = instrs(&format!(
                "# escape=`\nFROM a\nWORKDIR {word}\nENV X={word}\nCOPY {word} /x"
            ));
            let [Instr::Workdir(w), Instr::Env(kv), Instr::Copy(c)] = p.as_slice() else {
                panic!("{p:?}")
            };
            for raw in [w, &kv[0].1, &c.sources[0]] {
                assert_eq!(expand(raw, &sc), want, "{word}");
            }
        }
    }

    #[test]
    fn words_handle_quotes() {
        assert_eq!(
            words("a 'b c' \"d \\\" e\" f\\ g").unwrap(),
            ["a", "b c", "d \" e", "f g"]
        );
        assert!(words("'x").is_err());
        assert_eq!(words("").unwrap(), Vec::<String>::new());
        assert_eq!(words("''").unwrap(), [""]);
    }

    fn cases() -> ProptestConfig {
        ProptestConfig::with_cases(
            std::env::var("PROPTEST_CASES")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(64),
        )
    }

    proptest! {
        #![proptest_config(cases())]

        #[test]
        fn parse_never_panics(s in "\\PC{0,300}") {
            let _ = parse(&s);
        }

        #[test]
        fn parse_never_panics_on_dockerfile_shaped_text(
            lines in proptest::collection::vec(
                (
                    proptest::sample::select(vec![
                        "FROM", "RUN", "ENV", "ARG", "COPY", "ADD", "WORKDIR", "USER", "CMD", "SHELL",
                        "EXPOSE", "LABEL", "VOLUME", "#", "",
                    ]),
                    "[ -~]{0,30}",
                    proptest::bool::ANY,
                ),
                0..12,
            )
        ) {
            let mut t = String::new();
            for (kw, rest, cont) in lines {
                t.push_str(&format!("{kw} {rest}{}\n", if cont { " \\" } else { "" }));
            }
            let _ = parse(&t);
            let _ = expand(&t, &BTreeMap::new());
        }

        #[test]
        fn words_roundtrip_shell_quoted(ws in proptest::collection::vec("[ -~]{0,12}", 0..6)) {
            let line = ws.iter().map(|w| shell_quote(w)).collect::<Vec<_>>().join(" ");
            prop_assert_eq!(words(&line).unwrap(), ws);
        }

        #[test]
        fn run_lines_keep_order_and_line_numbers(cmds in proptest::collection::vec("[a-z]{1,8}", 1..8)) {
            let mut t = String::from("FROM x\n");
            for c in &cmds { t.push_str(&format!("RUN {c}\n")); }
            let d = parse(&t).unwrap();
            let got: Vec<(usize, String)> = d.instructions.iter().map(|l| match &l.instr {
                Instr::Run(Exec::Shell(s)) => (l.line, s.clone()),
                other => panic!("{other:?}"),
            }).collect();
            let want: Vec<(usize, String)> = cmds.iter().enumerate().map(|(i, c)| (i + 2, c.clone())).collect();
            prop_assert_eq!(got, want);
        }

        #[test]
        fn expand_without_dollars_is_identity(s in "[^$\\\\]{0,40}") {
            prop_assert_eq!(expand(&s, &BTreeMap::new()), s);
        }
    }
}
