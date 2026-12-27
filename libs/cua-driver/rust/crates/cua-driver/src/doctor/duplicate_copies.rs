// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Other copies of Cua Driver.app that macOS knows about.
//!
//! A Mac can hold several copies of `CuaDriver.app`: an old release in
//! `~/Downloads`, one in the Trash, a benchmark folder. macOS resolves a bundle
//! id, an `open -a CuaDriver` and a System Settings permission row to *one* of
//! the registered copies, not necessarily the installed one.
//!
//! This finds them (LaunchServices' `lsregister -dump` plus Spotlight's
//! `mdfind`), and `cua-driver doctor --fix` makes LaunchServices forget them
//! with `lsregister -u`. It never deletes a file. The installer does the same
//! in shell (`unregister_other_cua_driver_copies` in
//! `scripts/_install-common.sh`); keep the two algorithms in step.

use super::command::Run;
use super::{canonical, Probe};
use std::path::{Path, PathBuf};
use std::time::Duration;

const LSREGISTER: &str = "/System/Library/Frameworks/CoreServices.framework/Versions/A/\
Frameworks/LaunchServices.framework/Versions/A/Support/lsregister";
const MDFIND: &str = "/usr/bin/mdfind";
const PLUTIL: &str = "/usr/bin/plutil";

/// How long the (slow) LaunchServices dump may take before we give up on it.
const DUMP_TIMEOUT: Duration = Duration::from_secs(180);
const QUICK_TIMEOUT: Duration = Duration::from_secs(20);

/// One app bundle that is not the installed one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppCopy {
    path: PathBuf,
    version: Option<String>,
    /// False when the registration outlived the files (a deleted copy).
    exists: bool,
    /// LaunchServices has this copy registered, so macOS can launch it. A copy
    /// that only Spotlight lists is on disk but is not launched by `open -a`.
    registered: bool,
}

impl AppCopy {
    fn describe(&self) -> String {
        let path = self.path.display();
        match (&self.version, self.exists) {
            (Some(version), true) => format!("{path} (version {version})"),
            (None, true) => path.to_string(),
            (Some(version), false) => format!("{path} (version {version}, files gone)"),
            (None, false) => format!("{path} (files gone)"),
        }
    }
}

/// The bundle paths in an `lsregister -dump` whose `identifier:` is exactly
/// `bundle_id`. A line of dashes ends each block, and a `path:` line ends with
/// a `(0x…)` record id.
fn parse_lsregister_dump(dump: &str, bundle_id: &str) -> Vec<PathBuf> {
    fn field<'a>(line: &'a str, name: &str) -> Option<&'a str> {
        let value = line.strip_prefix(name)?;
        value.starts_with(char::is_whitespace).then(|| value.trim())
    }
    let mut found = Vec::new();
    let (mut path, mut matches) = (None, false);
    for line in dump.lines().chain(["----------"]) {
        if line.starts_with("----------") {
            found.extend(path.take().filter(|_| matches).map(PathBuf::from));
            matches = false;
        } else if let Some(value) = field(line, "path:") {
            path = Some(match value.rfind(" (0x") {
                Some(index) if value.ends_with(')') => &value[..index],
                _ => value,
            });
        } else if let Some(value) = field(line, "identifier:") {
            matches = value == bundle_id;
        }
    }
    found
}

/// The copies that are not `active`, from every `(path, registered)` pair macOS
/// reported. A path reported both ways counts as registered.
fn other_copies(
    active: &Path,
    reported: impl IntoIterator<Item = (PathBuf, bool)>,
    version_of: impl Fn(&Path) -> Option<String>,
) -> Vec<AppCopy> {
    let active_real = canonical(active);
    let mut copies: Vec<AppCopy> = Vec::new();
    for (path, registered) in reported {
        if path == active || canonical(&path) == active_real {
            continue;
        }
        if let Some(seen) = copies.iter_mut().find(|copy| copy.path == path) {
            seen.registered |= registered;
            continue;
        }
        let exists = path.is_dir();
        copies.push(AppCopy {
            version: exists.then(|| version_of(&path)).flatten(),
            path,
            exists,
            registered,
        });
    }
    copies.sort_by(|a, b| a.path.cmp(&b.path));
    copies
}

/// Every other bundle with `bundle_id` that LaunchServices or Spotlight knows.
/// Without a LaunchServices dump the Spotlight hits count as registered, so the
/// doctor errs on the side of warning.
fn discover(active: &Path, bundle_id: &str, run: Run) -> Vec<AppCopy> {
    let dump = run(LSREGISTER, &["-dump"], DUMP_TIMEOUT);
    let registered = dump
        .iter()
        .flat_map(|dump| parse_lsregister_dump(dump, bundle_id))
        .map(|path| (path, true));
    let query = format!("kMDItemCFBundleIdentifier == '{bundle_id}'");
    let indexed = run(MDFIND, &[&query], QUICK_TIMEOUT).unwrap_or_default();
    let indexed = indexed
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| (PathBuf::from(line), dump.is_err()));
    other_copies(active, registered.chain(indexed), |bundle| {
        bundle_version_of(bundle, run)
    })
}

pub fn bundle_version_of(bundle: &Path, run: Run) -> Option<String> {
    let plist = bundle.join("Contents/Info.plist");
    let key = "CFBundleShortVersionString";
    let args = ["-extract", key, "raw", "-o", "-", plist.to_str()?];
    let version = run(PLUTIL, &args, QUICK_TIMEOUT).ok()?;
    Some(version.trim().to_owned()).filter(|version| !version.is_empty())
}

/// A copy that `--fix` asked macOS to forget, and whether it did.
type Outcome = (AppCopy, bool);

/// Make LaunchServices forget every copy. Files are never touched.
fn unregister(copies: Vec<AppCopy>, run: Run) -> Vec<Outcome> {
    copies
        .into_iter()
        .map(|copy| {
            let args = ["-u", &copy.path.to_string_lossy()];
            let done = run(LSREGISTER, &args, QUICK_TIMEOUT).is_ok();
            (copy, done)
        })
        .collect()
}

/// Probe for other copies of `app_name` beside `active`. With `fix`, make
/// macOS forget them first.
pub fn duplicate_copies_probe(
    active: &Path,
    app_name: &str,
    bundle_id: &str,
    fix: bool,
    run: Run,
) -> Probe {
    let (registered, indexed_only): (Vec<_>, Vec<_>) = discover(active, bundle_id, run)
        .into_iter()
        .partition(|copy| copy.registered);
    if registered.is_empty() {
        return only_copy_probe(active, &indexed_only);
    }
    if !fix {
        return duplicates_probe(active, app_name, &registered);
    }
    let outcomes = unregister(registered, run);
    let mut remaining = discover(active, bundle_id, run);
    remaining.retain(|copy| copy.registered);
    fixed_probe(active, &outcomes, &remaining)
}

const LABEL: &str = "duplicate copies";

fn plural(count: usize) -> &'static str {
    if count == 1 {
        "copy"
    } else {
        "copies"
    }
}

fn list(copies: &[AppCopy]) -> String {
    let lines: Vec<_> = copies
        .iter()
        .map(|copy| format!("- {}", copy.describe()))
        .collect();
    lines.join("\n")
}

fn only_copy_probe(active: &Path, indexed_only: &[AppCopy]) -> Probe {
    let message = format!("only {} is registered with macOS", active.display());
    let probe = Probe::ok(LABEL, message);
    let count = indexed_only.len();
    let them = match count {
        0 => return probe,
        1 => "it",
        _ => "them",
    };
    probe.with_detail(format!(
        "Spotlight also lists {count} {} on disk that macOS does not launch:\n{}\n\
         Delete {them} when you no longer need {them}.",
        plural(count),
        list(indexed_only),
    ))
}

fn duplicates_probe(active: &Path, app_name: &str, copies: &[AppCopy]) -> Probe {
    let message = format!(
        "{} other {} of {app_name} known to macOS; it can open or label permissions \
         with one of them instead of {}",
        copies.len(),
        plural(copies.len()),
        active.display()
    );
    Probe::warn(LABEL, message).with_detail(format!(
        "{}\nRun `cua-driver doctor --fix` to make macOS forget them. No files are deleted.",
        list(copies)
    ))
}

/// What `--fix` did, and what macOS still reports afterwards.
fn fixed_probe(active: &Path, outcomes: &[Outcome], remaining: &[AppCopy]) -> Probe {
    let total = outcomes.len();
    let done = outcomes.iter().filter(|(_, done)| *done).count();
    let mut detail = String::new();
    for (copy, done) in outcomes {
        let name = copy.describe();
        detail += &if *done {
            format!("unregistered {name}\n")
        } else {
            let path = copy.path.to_string_lossy();
            format!("could not unregister {name}: `lsregister -u {path}` failed\n")
        };
    }
    detail += "No files were deleted; remove the old copies yourself if you do not need them.";
    if !remaining.is_empty() {
        let left = remaining.len();
        detail += &format!(
            "\nmacOS still reports {left} {} (it re-registers apps it can see in indexed \
             folders). Move or delete:\n{}",
            plural(left),
            list(remaining)
        );
        let message = format!(
            "unregistered {done} of {total} other {}, but macOS still knows {left}",
            plural(total)
        );
        return Probe::warn(LABEL, message).with_detail(detail);
    }
    if done < total {
        let message = format!("could not unregister {} of {total} copies", total - done);
        return Probe::warn(LABEL, message).with_detail(detail);
    }
    let message = format!(
        "unregistered {done} other {}; macOS will now only use {}",
        plural(done),
        active.display()
    );
    Probe::ok(LABEL, message).with_detail(detail)
}

#[cfg(test)]
mod tests {
    use super::super::Status;
    use super::*;

    const DUMP: &str = "\
--------------------------------------------------------------------------------
bundle id:                  Cua Driver (0xf0ac)
path:                       /Applications/CuaDriver.app (0x10268)
name:                       Cua Driver
identifier:                 com.trycua.driver
version:                    0.36 ({length = 32, bytes = 0x00})
infoDictionary:             14 values (144140 (0x2330c))
                            {
                                CFBundleIdentifier = \"com.trycua.driver\";
                            }
--------------------------------------------------------------------------------
bundle id:                  CuaDriver-0.34.0 (0x1)
path:                       /Users/me/.Trash/Old Apps/CuaDriver.app (0x2)
identifier:                 com.trycua.driver
--------------------------------------------------------------------------------
bundle id:                  Cua Driver Local (0x3)
path:                       /Applications/CuaDriverLocal.app (0x4)
identifier:                 com.trycua.driver.local
--------------------------------------------------------------------------------
bundle id:                  Other (0x5)
path:                       /tmp/bench/CuaDriver.app (0x6)
identifier:                 com.trycua.driver
--------------------------------------------------------------------------------
";

    #[test]
    fn dump_parser_returns_every_bundle_with_the_exact_identifier() {
        assert_eq!(
            parse_lsregister_dump(DUMP, "com.trycua.driver"),
            [
                PathBuf::from("/Applications/CuaDriver.app"),
                PathBuf::from("/Users/me/.Trash/Old Apps/CuaDriver.app"),
                PathBuf::from("/tmp/bench/CuaDriver.app"),
            ],
            "the local product (com.trycua.driver.local) must not match, \
             and a path with spaces and its (0x..) record id parse cleanly"
        );
        assert_eq!(
            parse_lsregister_dump(DUMP, "com.trycua.driver.local"),
            [PathBuf::from("/Applications/CuaDriverLocal.app")]
        );
    }

    #[test]
    fn a_second_bundle_at_another_path_is_found_and_the_installed_one_is_not() {
        let root = tempfile::tempdir().unwrap();
        let active = root.path().join("Applications/CuaDriver.app");
        let old = root.path().join("Downloads/CuaDriver.app");
        let gone = root.path().join(".Trash/CuaDriver.app");
        std::fs::create_dir_all(&active).unwrap();
        std::fs::create_dir_all(&old).unwrap();
        let alias = root.path().join("alias.app");
        std::os::unix::fs::symlink(&active, &alias).unwrap();

        let copies = other_copies(
            &active,
            [
                (active.clone(), true),
                (old.clone(), false),
                (old.clone(), true),
                (gone.clone(), true),
                (alias, true),
            ],
            |path| (path == old).then(|| "0.34.0".to_owned()),
        );

        assert_eq!(
            copies,
            [
                AppCopy {
                    path: gone,
                    version: None,
                    exists: false,
                    registered: true
                },
                AppCopy {
                    path: old,
                    version: Some("0.34.0".to_owned()),
                    exists: true,
                    registered: true
                },
            ]
        );
    }

    #[test]
    fn discover_merges_launchservices_and_spotlight_and_reads_versions() {
        let root = tempfile::tempdir().unwrap();
        let active = root.path().join("Applications/CuaDriver.app");
        let old = root.path().join("tmp/CuaDriver.app");
        let indexed = root.path().join("images/CuaDriver.app");
        for dir in [&active, &old, &indexed] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let dump = format!(
            "{sep}\npath:   {} (0x1)\nidentifier:   com.trycua.driver\n\
             {sep}\npath:   {} (0x2)\nidentifier:   com.trycua.driver\n",
            active.display(),
            old.display(),
            sep = "-".repeat(40)
        );
        let spotlight = format!("{}\n{}\n\n", active.display(), indexed.display());
        let run = move |program: &str, args: &[&str], _: Duration| -> Result<String, String> {
            match (program, args.first().copied()) {
                (LSREGISTER, Some("-dump")) => Ok(dump.clone()),
                (MDFIND, _) => Ok(spotlight.clone()),
                (PLUTIL, _) => Ok("0.36.0\n".to_owned()),
                _ => Err(String::new()),
            }
        };

        let copies = discover(&active, "com.trycua.driver", &run);

        let paths: Vec<_> = copies.iter().map(|c| c.path.clone()).collect();
        assert_eq!(paths, [indexed.clone(), old.clone()]);
        assert!(copies
            .iter()
            .all(|c| c.version.as_deref() == Some("0.36.0")));
        // Only LaunchServices' own dump makes a copy launchable; Spotlight alone
        // just means the files exist.
        let registered: Vec<_> = copies.iter().map(|c| c.registered).collect();
        assert_eq!(registered, [false, true]);
    }

    #[test]
    fn without_a_launchservices_dump_spotlight_hits_count_as_registered() {
        let root = tempfile::tempdir().unwrap();
        let active = root.path().join("Applications/CuaDriver.app");
        let found = root.path().join("tmp/CuaDriver.app");
        std::fs::create_dir_all(&found).unwrap();
        let spotlight = format!("{}\n", found.display());
        let run = move |program: &str, _: &[&str], _: Duration| -> Result<String, String> {
            (program == MDFIND)
                .then(|| spotlight.clone())
                .ok_or_else(String::new)
        };

        let copies = discover(&active, "com.trycua.driver", &run);

        assert_eq!(copies.len(), 1);
        assert!(copies[0].registered, "cannot prove it is unregistered");
    }

    fn copy(path: &str, version: Option<&str>) -> AppCopy {
        AppCopy {
            path: path.into(),
            version: version.map(str::to_owned),
            exists: true,
            registered: true,
        }
    }

    const ACTIVE: &str = "/Applications/CuaDriver.app";

    #[test]
    fn copies_only_spotlight_lists_do_not_raise_a_warning() {
        let indexed = [copy("/Users/me/Downloads/CuaDriver.app", Some("0.34.0"))];
        let probe = only_copy_probe(Path::new(ACTIVE), &indexed);
        assert_eq!(probe.status, Status::Ok);
        assert!(probe.message.contains("only /Applications/CuaDriver.app"));
        let detail = probe.detail.unwrap();
        assert!(detail.contains("Spotlight also lists 1 copy on disk that macOS does not launch"));
        assert!(detail.contains("Downloads/CuaDriver.app (version 0.34.0)"));
    }

    #[test]
    fn fix_unregisters_each_copy_and_deletes_nothing() {
        let calls = std::cell::RefCell::new(Vec::<Vec<String>>::new());
        let dump = DUMP.replace("/tmp/bench/", "/bad/");
        let run = |program: &str, args: &[&str], _: Duration| -> Result<String, String> {
            if args == ["-dump"] {
                return Ok(dump.clone());
            }
            let call = [program].into_iter().chain(args.iter().copied());
            calls.borrow_mut().push(call.map(str::to_owned).collect());
            match args.last() {
                Some(&"/bad/CuaDriver.app") => Err("refused".to_owned()),
                _ => Ok(String::new()),
            }
        };
        let probe = |fix| {
            calls.borrow_mut().clear();
            let active = Path::new(ACTIVE);
            duplicate_copies_probe(active, "CuaDriver", "com.trycua.driver", fix, &run)
        };

        let warned = probe(false);
        assert_eq!(warned.status, Status::Warn);
        assert!(warned.message.contains("2 other copies of CuaDriver"));
        assert!(warned.detail.unwrap().contains("cua-driver doctor --fix"));
        let unregistered = |calls: &[Vec<String>]| -> Vec<Vec<String>> {
            let calls = calls.iter().filter(|call| call[0] == LSREGISTER);
            calls.cloned().collect()
        };
        assert!(unregistered(&calls.borrow()).is_empty());

        let fixed = probe(true);
        assert_eq!(fixed.status, Status::Warn);
        assert!(fixed
            .message
            .starts_with("unregistered 1 of 2 other copies"));
        assert_eq!(
            unregistered(&calls.borrow()),
            [
                [LSREGISTER, "-u", "/Users/me/.Trash/Old Apps/CuaDriver.app"],
                [LSREGISTER, "-u", "/bad/CuaDriver.app"],
            ]
        );
    }

    #[test]
    fn fix_reports_what_it_unregistered_and_what_macos_still_knows() {
        let active = Path::new(ACTIVE);
        let a = copy("/tmp/a/CuaDriver.app", Some("0.34.0"));
        let b = copy("/tmp/b/CuaDriver.app", None);
        let outcomes = [(a.clone(), true), (b.clone(), true)];

        let clean = fixed_probe(active, &outcomes, &[]);
        assert_eq!(clean.status, Status::Ok);
        assert!(clean.message.contains(
            "unregistered 2 other copies; macOS will now only use /Applications/CuaDriver.app"
        ));
        assert!(clean.detail.unwrap().contains("No files were deleted"));

        let reregistered = fixed_probe(active, &outcomes, &[b]);
        assert_eq!(reregistered.status, Status::Warn);
        assert!(reregistered.message.contains("macOS still knows 1"));
        assert!(reregistered.detail.unwrap().contains("Move or delete"));

        let failed = fixed_probe(active, &[(a, false)], &[]);
        assert_eq!(failed.status, Status::Warn);
        assert!(failed.message.contains("could not unregister 1 of 1"));
    }
}
