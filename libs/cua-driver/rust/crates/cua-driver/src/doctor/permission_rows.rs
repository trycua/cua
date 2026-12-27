// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Permission rows in the macOS TCC databases that belong to another path or
//! version of Cua Driver. The databases are only ever read.

use super::command::Run;
use super::{canonical, count, Probe};
use serde_json::json;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

const SQLITE3: &str = "/usr/bin/sqlite3";
const QUERY_TIMEOUT: Duration = Duration::from_secs(20);
const TCC_DB: &str = "Library/Application Support/com.apple.TCC/TCC.db";
const QUERY: &str = "SELECT service, client, client_type FROM access \
                     WHERE client = 'com.trycua.driver' \
                     OR client = 'com.trycua.driver.local' \
                     OR client LIKE '%cua-driver%' \
                     OR client LIKE '%CuaDriver%';";

const REMOVE_ROWS_HELP: &str = "To remove one stale row: System Settings > Privacy & Security > \
Accessibility (and Screen & System Audio Recording), select the extra Cua Driver entry and click \
the minus button.\nTo clear every Cua Driver row and start over: `tccutil reset Accessibility \
com.trycua.driver`, `tccutil reset ScreenCapture com.trycua.driver`, then \
`cua-driver permissions grant`.";

/// One row of the TCC `access` table that mentions Cua Driver.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TccRow {
    service: String,
    client: String,
    /// 0 = bundle identifier, 1 = absolute path of an executable.
    client_type: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Contents {
    Rows(Vec<TccRow>),
    Missing,
    /// macOS refused, typically because the invoking app lacks Full Disk Access.
    PermissionDenied,
    Error(String),
}

/// The Cua Driver rows of one TCC database.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TccDatabase {
    /// `"system"` or `"user"`.
    scope: &'static str,
    path: PathBuf,
    contents: Contents,
}

/// The system database holds Accessibility and Screen Recording; the user's
/// holds per-user grants such as Automation.
#[derive(Debug)]
pub struct TccDatabases {
    system: TccDatabase,
    user: TccDatabase,
}

impl TccDatabases {
    pub fn read(home: Option<&Path>, run: Run) -> Self {
        Self {
            system: TccDatabase::read("system", &Path::new("/").join(TCC_DB), run),
            user: match home {
                Some(home) => TccDatabase::read("user", &home.join(TCC_DB), run),
                None => TccDatabase {
                    scope: "user",
                    path: Path::new("~").join(TCC_DB),
                    contents: Contents::Error("HOME is not set".to_owned()),
                },
            },
        }
    }
}

impl TccDatabase {
    fn read(scope: &'static str, path: &Path, run: Run) -> Self {
        let contents = match std::fs::File::open(path) {
            Ok(_) => Contents::query(path, run),
            Err(error) if error.kind() == ErrorKind::NotFound => Contents::Missing,
            Err(error) if error.kind() == ErrorKind::PermissionDenied => Contents::PermissionDenied,
            Err(error) => Contents::Error(error.to_string()),
        };
        Self {
            scope,
            path: path.to_owned(),
            contents,
        }
    }

    fn rows(&self) -> &[TccRow] {
        match &self.contents {
            Contents::Rows(rows) => rows,
            _ => &[],
        }
    }

    /// Why this database says nothing about stale rows. A missing user
    /// database is fine: macOS creates it on demand.
    fn unchecked(&self) -> Option<String> {
        match &self.contents {
            Contents::Missing if self.scope == "user" => None,
            contents => contents.problem(),
        }
    }

    fn name(&self) -> String {
        format!("{} TCC database ({})", self.scope, self.path.display())
    }

    fn describe(&self) -> String {
        let state = self.contents.problem().unwrap_or_else(|| {
            let rows = count(self.rows().len(), "matching row");
            format!("checked ({rows}, no stale path rows)")
        });
        format!("{}: {state}", self.name())
    }
}

impl Contents {
    fn query(db: &Path, run: Run) -> Self {
        let db = db.to_string_lossy();
        let args = [
            "-readonly",
            "-cmd",
            ".timeout 5000",
            "-separator",
            "|",
            &db,
            QUERY,
        ];
        match run(SQLITE3, &args, QUERY_TIMEOUT) {
            Ok(output) => Self::Rows(parse_tcc_rows(&output)),
            Err(error) => {
                let reason = error.to_ascii_lowercase();
                let denied = [
                    "authorization denied",
                    "operation not permitted",
                    "permission denied",
                ];
                if denied.iter().any(|denial| reason.contains(denial)) {
                    Self::PermissionDenied
                } else {
                    Self::Error(error)
                }
            }
        }
    }

    fn problem(&self) -> Option<String> {
        match self {
            Self::Rows(_) => None,
            Self::Missing => Some("not found".to_owned()),
            Self::PermissionDenied => Some("unreadable (requires Full Disk Access)".to_owned()),
            Self::Error(error) => Some(format!("could not be read ({error})")),
        }
    }
}

fn parse_tcc_rows(output: &str) -> Vec<TccRow> {
    output
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, '|');
            Some(TccRow {
                service: parts.next()?.to_owned(),
                client: parts.next()?.to_owned(),
                client_type: parts.next()?.trim().parse().ok()?,
            })
        })
        .collect()
}

/// Probe for rows tied to a different path or version than `active_executable`.
///
/// A row keyed by bundle id follows whichever copy macOS resolves; one keyed by
/// an absolute path belongs to that exact executable, and is stale unless it is
/// the installed one. A database that could not be read is reported as not
/// checked, never as clean.
pub fn permission_row_probe(
    active_executable: &Path,
    TccDatabases { system, user }: &TccDatabases,
    version_of: impl Fn(&Path) -> Option<String>,
) -> Probe {
    let label = "permission rows";
    let active_real = canonical(active_executable);
    let is_stale = |row: &&TccRow| {
        let path = Path::new(&row.client);
        row.client_type == 1 && path != active_executable && canonical(path) != active_real
    };
    let mut lines = Vec::new();
    let mut databases = Vec::new();
    for database in [system, user] {
        let stale: Vec<_> = database.rows().iter().filter(is_stale).collect();
        lines.extend(
            stale
                .iter()
                .map(|row| describe_stale_row(row, database.scope, &version_of)),
        );
        databases.push(database_data(database, stale.len()));
    }
    let stale = lines.len();
    let data = json!({ "databases": databases, "stale_count": stale });

    if stale > 0 {
        for database in [system, user] {
            if database.unchecked().is_some() {
                lines.push(format!("Note: {}", database.describe()));
            }
        }
        let message = format!(
            "{} to a different Cua Driver path or version than {}",
            if stale == 1 {
                "1 permission row belongs".to_owned()
            } else {
                format!("{stale} permission rows belong")
            },
            active_executable.display()
        );
        return Probe::warn(label, message)
            .with_detail(format!("{}\n{REMOVE_ROWS_HELP}", lines.join("\n")))
            .with_data(data);
    }

    let unread = |database: &TccDatabase, problem: &str| {
        let is = match database.contents {
            Contents::PermissionDenied => "is ",
            _ => "",
        };
        format!("{} {is}{problem}", database.name())
    };
    let message = match (system.unchecked(), user.unchecked()) {
        (None, None) => {
            return Probe::ok(label, "none tied to another path or version").with_data(data)
        }
        (Some(problem), None) => format!("not checked: {}", unread(system, &problem)),
        (None, Some(problem)) => format!(
            "not fully checked: system TCC database has no stale rows; {}",
            unread(user, &problem)
        ),
        (Some(problem), Some(_))
            if system.contents == Contents::PermissionDenied
                && system.contents == user.contents =>
        {
            format!("not checked: system and user TCC databases are {problem}")
        }
        _ => format!("not checked: {}; {}", system.describe(), user.describe()),
    };
    let mut detail = format!("{}\n{}", system.describe(), user.describe());
    if system.unchecked().is_some() {
        detail += "\nAccessibility and Screen Recording grants live in the system TCC database, \
                   so they could not be verified.";
    }
    Probe::ok(label, message)
        .with_detail(detail)
        .with_data(data)
}

fn describe_stale_row(
    row: &TccRow,
    scope: &str,
    version_of: impl Fn(&Path) -> Option<String>,
) -> String {
    let service = match row.service.as_str() {
        "kTCCServiceAccessibility" => "Accessibility",
        "kTCCServiceScreenCapture" => "Screen Recording",
        other => other,
    };
    let version = row
        .client
        .split_once("/Contents/MacOS/")
        .and_then(|(bundle, _)| version_of(Path::new(bundle)));
    let state = match (version, Path::new(&row.client).exists()) {
        (Some(version), true) => format!("version {version}"),
        (None, true) => "other copy".to_owned(),
        (Some(version), false) => format!("version {version}, files gone"),
        (None, false) => "files gone".to_owned(),
    };
    format!("- {service}: {} ({state}) [{scope}]", row.client)
}

fn database_data(database: &TccDatabase, stale: usize) -> serde_json::Value {
    let mut data = json!({
        "scope": database.scope,
        "path": database.path.to_string_lossy(),
        "status": match &database.contents {
            Contents::Rows(_) => "ok",
            Contents::Missing => "missing",
            Contents::PermissionDenied => "unreadable",
            Contents::Error(_) => "error",
        },
    });
    match &database.contents {
        Contents::Rows(rows) => {
            data["matching_rows"] = rows.len().into();
            data["stale_rows"] = stale.into();
        }
        Contents::Error(error) => data["error"] = error.as_str().into(),
        Contents::Missing | Contents::PermissionDenied => {}
    }
    data
}

#[cfg(test)]
mod tests {
    use super::super::Status;
    use super::*;

    const ACTIVE: &str = "/Applications/CuaDriver.app/Contents/MacOS/cua-driver";
    const SYSTEM_DB: &str = "/Library/Application Support/com.apple.TCC/TCC.db";
    const USER_DB: &str = "/tmp/user-tcc.db";

    /// The probe for these databases, with 0.34.0 as the version of every
    /// `old/CuaDriver.app`.
    fn probe(system: Contents, user: Contents) -> Probe {
        let database = |scope, path: &str, contents| TccDatabase {
            scope,
            path: path.into(),
            contents,
        };
        let databases = TccDatabases {
            system: database("system", SYSTEM_DB, system),
            user: database("user", USER_DB, user),
        };
        permission_row_probe(Path::new(ACTIVE), &databases, |bundle| {
            bundle
                .ends_with("old/CuaDriver.app")
                .then(|| "0.34.0".to_owned())
        })
    }

    fn clean() -> Contents {
        Contents::Rows(Vec::new())
    }

    #[test]
    fn permission_rows_tied_to_another_path_are_flagged_with_removal_steps() {
        let rows = parse_tcc_rows(
            "kTCCServiceAccessibility|com.trycua.driver|0\n\
             kTCCServiceAccessibility|/Applications/CuaDriver.app/Contents/MacOS/cua-driver|1\n\
             kTCCServiceScreenCapture|/opt/old/CuaDriver.app/Contents/MacOS/cua-driver|1\n",
        );
        let probe = probe(Contents::Rows(rows), Contents::Missing);
        assert_eq!(probe.status, Status::Warn);
        assert!(probe
            .message
            .starts_with("1 permission row belongs to a different"));
        let detail = probe.detail.unwrap();
        assert!(detail.contains(
            "- Screen Recording: /opt/old/CuaDriver.app/Contents/MacOS/cua-driver \
             (version 0.34.0, files gone) [system]"
        ));
        assert!(detail.contains("click the minus button"));
        assert!(detail.contains("tccutil reset Accessibility com.trycua.driver"));
        let data = probe.data.unwrap();
        assert_eq!(data["stale_count"], 1);
        assert_eq!(data["databases"][0]["matching_rows"], 3);
        assert_eq!(data["databases"][0]["stale_rows"], 1);
    }

    #[test]
    fn a_database_that_was_not_read_is_never_reported_as_clean() {
        let denied = || Contents::PermissionDenied;
        for (system, user, message) in [
            (clean(), clean(), "none tied to another path or version"),
            // macOS creates the user's database on demand.
            (
                clean(),
                Contents::Missing,
                "none tied to another path or version",
            ),
            (
                denied(),
                clean(),
                "not checked: system TCC database (/Library/Application Support/com.apple.TCC/TCC.db) \
                 is unreadable (requires Full Disk Access)",
            ),
            (
                Contents::Missing,
                clean(),
                "not checked: system TCC database (/Library/Application Support/com.apple.TCC/TCC.db) \
                 not found",
            ),
            (
                clean(),
                denied(),
                "not fully checked: system TCC database has no stale rows; user TCC database \
                 (/tmp/user-tcc.db) is unreadable (requires Full Disk Access)",
            ),
            (
                denied(),
                denied(),
                "not checked: system and user TCC databases are unreadable (requires Full Disk Access)",
            ),
            (
                denied(),
                Contents::Error("locked".to_owned()),
                "not checked: system TCC database (/Library/Application Support/com.apple.TCC/TCC.db): \
                 unreadable (requires Full Disk Access); user TCC database (/tmp/user-tcc.db): \
                 could not be read (locked)",
            ),
        ] {
            let system_read = system == clean();
            let probe = probe(system, user);
            assert_eq!((probe.status, probe.message.as_str()), (Status::Ok, message));
            if let Some(detail) = probe.detail {
                assert_eq!(!detail.contains("could not be verified"), system_read);
            }
        }
    }

    #[test]
    fn a_stale_row_still_mentions_the_database_that_was_not_read() {
        let stale = parse_tcc_rows(
            "kTCCServiceAppleEvents|/opt/old/CuaDriver.app/Contents/MacOS/cua-driver|1\n",
        );
        let probe = probe(Contents::PermissionDenied, Contents::Rows(stale));
        assert_eq!(probe.status, Status::Warn);
        let detail = probe.detail.unwrap();
        assert!(detail.contains("[user]"));
        assert!(detail.contains("Note: system TCC database"));
        assert!(detail.contains("unreadable (requires Full Disk Access)"));
    }

    #[test]
    fn reading_asks_sqlite_readonly_and_classifies_refusals() {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("tcc.db");
        std::fs::write(&db, b"").unwrap();
        let read = |answer: Result<&str, &str>| {
            let run = |program: &str, args: &[&str], _: Duration| {
                assert_eq!((program, args[0]), (SQLITE3, "-readonly"));
                assert_eq!(args[args.len() - 2], db.to_string_lossy());
                answer.map(str::to_owned).map_err(str::to_owned)
            };
            TccDatabase::read("system", &db, &run).contents
        };
        assert_eq!(
            read(Ok("kTCCServiceScreenCapture|com.trycua.driver|0\n")),
            Contents::Rows(vec![TccRow {
                service: "kTCCServiceScreenCapture".to_owned(),
                client: "com.trycua.driver".to_owned(),
                client_type: 0,
            }])
        );
        for refusal in [
            "Error: unable to open database: authorization denied",
            "Error: Operation not permitted",
        ] {
            assert_eq!(read(Err(refusal)), Contents::PermissionDenied);
        }
        let locked = "Error: database is locked";
        assert_eq!(read(Err(locked)), Contents::Error(locked.to_owned()));

        // A missing database is not asked about, and not created.
        let missing = root.path().join("missing.db");
        let unasked = |_: &str, _: &[&str], _: Duration| panic!("must not run sqlite3");
        let read = TccDatabase::read("user", &missing, &unasked);
        assert_eq!(read.contents, Contents::Missing);
        assert!(!missing.exists());
    }

    #[test]
    fn both_databases_are_read_even_without_a_home() {
        let run = |_: &str, _: &[&str], _: Duration| Err("locked".to_owned());
        let TccDatabases { system, user } = TccDatabases::read(None, &run);
        assert_eq!(system.path, Path::new(SYSTEM_DB));
        assert_eq!(user.contents, Contents::Error("HOME is not set".to_owned()));
    }

    #[test]
    fn a_file_the_user_may_not_open_is_denied_without_asking_sqlite() {
        // Root bypasses POSIX mode bits.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("denied.db");
        std::fs::write(&db, b"").unwrap();
        std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o000)).unwrap();
        let unasked = |_: &str, _: &[&str], _: Duration| panic!("must not run sqlite3");
        let read = TccDatabase::read("system", &db, &unasked);
        assert_eq!(read.contents, Contents::PermissionDenied);
    }

    #[test]
    fn real_sqlite_databases_are_read() {
        if !Path::new(SQLITE3).is_file() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let read = |scope, name: &str, rows: &str| {
            let db = root.path().join(name);
            let sql = format!(
                "CREATE TABLE access (service TEXT, client TEXT, client_type INTEGER); \
                 INSERT INTO access VALUES {rows};"
            );
            let created = std::process::Command::new(SQLITE3)
                .arg(&db)
                .arg(sql)
                .status();
            assert!(created.unwrap().success());
            TccDatabase::read(scope, &db, &crate::doctor::command::run_program)
        };
        let databases = TccDatabases {
            system: read(
                "system",
                "system.db",
                "('kTCCServiceAccessibility', 'com.trycua.driver', 0), \
                 ('kTCCServiceScreenCapture', '/opt/old/CuaDriver.app/Contents/MacOS/cua-driver', 1), \
                 ('kTCCServiceScreenCapture', 'com.example.other', 0)",
            ),
            user: read(
                "user",
                "user.db",
                "('kTCCServiceAppleEvents', '/opt/old/cua-driver', 1)",
            ),
        };
        assert_eq!(databases.system.rows().len(), 2);
        let probe = permission_row_probe(Path::new(ACTIVE), &databases, |_| None);
        assert_eq!(probe.status, Status::Warn);
        assert!(probe.message.starts_with("2 permission rows belong"));
        let detail = probe.detail.unwrap();
        assert!(detail.contains("[system]") && detail.contains("[user]"));
    }
}
