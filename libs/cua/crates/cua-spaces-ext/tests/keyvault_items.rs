// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The daemon's capture backend turns what a provider exports into the
//! vault's per-secret records: cookies from the decrypted rows, files for the
//! rest, a domain choice filtering cookies, consent-gated files held back
//! unless the user picked them, and the inventory listing domains from the
//! plaintext columns of the cookie store (so no Keychain prompt).
//!
//! Host-safe: a deterministic in-memory provider and a `FakeHost`; nothing
//! reads a real profile.
#![cfg(unix)]

use std::collections::HashSet;
use std::io::Write;
use std::sync::Arc;

use cua_keyvault::ItemKind;
use cua_keyvault::broker::{Backend, CookieFilter, ImportSpec};
use cua_keyvault::record::{COOKIES_ENTRY, CookieRecord};
use cua_spaces::Spaces;
use cua_spaces_ext::daemon::keyvault::DaemonBackend;
use cua_spaces_ext::teleport::AppSessions;
use cua_teleport::bundle::BundleWriter;
use cua_teleport::{
    AppRef, ExportProvider, ExportRegistry, FakeHost, HostEffects, ManifestItem, Platform,
    TransferManifest, TransferScope, WindowRef,
};

/// A browser that exports decrypted cookie rows for three sites, two files
/// and a consent-gated `Web Data`.
struct Browser {
    host: Arc<dyn HostEffects>,
    /// The browser profile it reads (`None`: Default), written into the
    /// bytes of each file so a test can tell which profile was captured.
    profile: Option<String>,
}

const PATHS: [&str; 4] = [
    "Default/Bookmarks",
    "Default/Preferences",
    "Default/Web Data",
    "Default/Cookies",
];

impl ExportProvider for Browser {
    fn id(&self) -> &str {
        "chrome"
    }
    fn display_name(&self) -> &str {
        "Google Chrome"
    }
    fn host(&self) -> &dyn HostEffects {
        self.host.as_ref()
    }
    fn platform_supported(&self, _platform: Platform) -> bool {
        true
    }
    fn matches(&self, app: &AppRef) -> bool {
        app.app_id == "chrome"
    }
    fn app_ids(&self) -> &[&str] {
        &["chrome"]
    }
    fn manifest(
        &self,
        _app: &AppRef,
        _window: Option<&WindowRef>,
        scope: TransferScope,
    ) -> cua_teleport::Result<TransferManifest> {
        Ok(TransferManifest {
            provider_id: "chrome".into(),
            app_display_name: "Google Chrome".into(),
            scope,
            items: PATHS
                .iter()
                .map(|p| ManifestItem {
                    label: (*p).into(),
                    rel_path: (*p).into(),
                    est_bytes: 10,
                    count: None,
                    count_noun: None,
                    sensitive: false,
                    default_checked: true,
                })
                .collect(),
            total_est_bytes: 40,
            notes: vec![],
        })
    }
    fn capture_selected(
        &self,
        _app: &AppRef,
        scope: TransferScope,
        include: Option<&HashSet<String>>,
        out: &mut dyn Write,
    ) -> cua_teleport::Result<()> {
        let wants = |p: &str| include.is_none_or(|i| i.contains(p));
        let mut w = BundleWriter::new(out, "chrome", "Google Chrome", scope);
        for p in [
            "Default/Bookmarks",
            "Default/Preferences",
            "Default/Web Data",
        ] {
            if wants(p) {
                w.add_bytes(
                    p,
                    0o600,
                    match &self.profile {
                        Some(profile) => format!("bytes of {p} from {profile}"),
                        None => format!("bytes of {p}"),
                    }
                    .as_bytes(),
                )?;
            }
        }
        if wants("Default/Cookies") {
            let rows = serde_json::json!([
                row(".github.com", "user_session", "/", 0),
                row("api.github.com", "_gh_sess", "/", 0),
                row(".notion.so", "token_v2", "/", 13_397_000_000_000_000_i64),
                row(".doubleclick.net", "IDE", "/", 13_397_000_000_000_000_i64),
                row(".example.test", "pref", "/", 13_700_000_000_000_000_i64),
            ]);
            w.add_bytes(COOKIES_ENTRY, 0o600, rows.to_string().as_bytes())?;
        }
        w.finish()?;
        Ok(())
    }
}

fn row(host: &str, name: &str, path: &str, expires: i64) -> serde_json::Value {
    use base64::Engine as _;
    serde_json::json!({
        "host_key": host, "name": name, "path": path, "expires_utc": expires,
        "value": base64::engine::general_purpose::STANDARD.encode(format!("v-{name}")),
        "is_secure": true, "is_httponly": true, "samesite": 1
    })
}

fn backend() -> (DaemonBackend, tempfile::TempDir) {
    let reg = tempfile::tempdir().unwrap();
    let spaces = Spaces::builder()
        .home(reg.path())
        .operator_display(Arc::new(cua_spaces::operator::NoDisplay))
        .build();
    let mut registry = ExportRegistry::new();
    registry.register(Box::new(Browser {
        host: Arc::new(FakeHost::new()),
        profile: None,
    }));
    let sessions = Arc::new(AppSessions::from_registry(registry));
    (DaemonBackend::new(spaces, sessions), reg)
}

fn spec(paths: &[&str]) -> ImportSpec {
    ImportSpec {
        app: "chrome".into(),
        whole_app: true,
        paths: Some(paths.iter().map(|s| s.to_string()).collect()),
        ..Default::default()
    }
}

fn cookies(captured: &[cua_keyvault::broker::Captured]) -> Vec<(String, String)> {
    captured
        .iter()
        .filter(|c| c.meta.kind == ItemKind::Cookie)
        .map(|c| (c.meta.domain.clone().unwrap(), c.meta.key.clone()))
        .collect()
}

#[test]
fn a_browser_capture_is_one_item_per_cookie_and_file() {
    let (b, _reg) = backend();
    let out = b
        .capture(&spec(&[
            "Default/Bookmarks",
            "Default/Preferences",
            "Default/Cookies",
        ]))
        .unwrap();
    assert_eq!(out.len(), 7, "five cookies and two files");
    assert_eq!(
        cookies(&out)[0],
        (".github.com".to_string(), "user_session".to_string())
    );
    let files: Vec<&str> = out
        .iter()
        .filter(|c| c.meta.kind == ItemKind::File)
        .map(|c| c.meta.key.as_str())
        .collect();
    assert_eq!(files, ["Default/Bookmarks", "Default/Preferences"]);
    // Every item names its app and carries a versioned record, and a cookie
    // keeps its attributes (the path is part of its key).
    for c in &out {
        assert_eq!(c.meta.provider_id, "chrome");
        assert_eq!(c.meta.app_display, "Google Chrome");
    }
    let first = out
        .iter()
        .find(|c| c.meta.kind == ItemKind::Cookie)
        .unwrap();
    assert_eq!(first.payload.schema, "cookie@1");
    assert_eq!(first.meta.path.as_deref(), Some("/"));
    let rec: CookieRecord = serde_json::from_str(&first.payload.record).unwrap();
    assert!(rec.secure && rec.http_only && rec.same_site == 1);
    assert!(first.meta.session, "no expiry is a session cookie");
    // The metadata names no value.
    assert!(
        !serde_json::to_string(&first.meta)
            .unwrap()
            .contains("v-user_session")
    );
}

#[test]
fn a_domain_choice_filters_cookies_by_site_and_leaves_files_alone() {
    let (b, _reg) = backend();
    let mut s = spec(&["Default/Bookmarks", "Default/Cookies"]);
    s.domains = Some(vec!["github.com".into(), "notion.so".into()]);
    let out = b.capture(&s).unwrap();
    assert_eq!(
        cookies(&out),
        [
            (".github.com".into(), "user_session".into()),
            ("api.github.com".into(), "_gh_sess".into()),
            (".notion.so".into(), "token_v2".into()),
        ],
        "api.github.com belongs to github.com; the tracker and the other site are gone"
    );
    assert_eq!(
        out.iter().filter(|c| c.meta.kind == ItemKind::File).count(),
        1
    );
    // An empty choice sends no cookies at all.
    s.domains = Some(vec![]);
    assert!(cookies(&b.capture(&s).unwrap()).is_empty());
    // Cookie minimization still applies: session cookies only.
    let mut s = spec(&["Default/Cookies"]);
    s.cookies = CookieFilter {
        session_only: true,
        drop_long_lived: false,
    };
    assert_eq!(cookies(&b.capture(&s).unwrap()).len(), 2);
}

#[test]
fn consent_gated_files_need_the_user_to_pick_them() {
    let (b, _reg) = backend();
    // `Web Data` holds sign-in refresh tokens: in the provider's default
    // selection it is not exported...
    let out = b.capture(&ImportSpec {
        app: "chrome".into(),
        whole_app: true,
        paths: None,
        ..Default::default()
    });
    let keys: Vec<String> = out.unwrap().iter().map(|c| c.meta.key.clone()).collect();
    assert!(!keys.iter().any(|k| k.ends_with("Web Data")), "{keys:?}");
    // ...and when the user explicitly picks it, it is.
    let out = b.capture(&spec(&["Default/Web Data"])).unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].meta.key, "Default/Web Data");
}

#[test]
fn the_inventory_counts_cookies_per_site_without_decrypting_anything() {
    use cua_teleport::browser_cookies::{TestCookieRow, write_cookies_db_for_tests};
    let home = tempfile::tempdir().unwrap();
    let profile = home
        .path()
        .join("Library/Application Support/Google/Chrome/Default");
    let row = |host: &'static str, name: &'static str, expires: i64| TestCookieRow {
        host_key: host,
        name,
        // Not a valid ciphertext: the inventory must never try to read it.
        encrypted_value: b"v10-not-decryptable".to_vec(),
        path: "/",
        expires_utc: expires,
        is_secure: true,
        is_httponly: true,
        samesite: 1,
    };
    write_cookies_db_for_tests(
        &profile,
        &[
            row(".github.com", "user_session", 0),
            row("api.github.com", "_gh_sess", 0),
            row(".github.com", "_ga", 13_700_000_000_000_000),
            row(".doubleclick.net", "IDE", 13_700_000_000_000_000),
            row(".accounts.google.com", "SID", 13_700_000_000_000_000),
        ],
    )
    .unwrap();
    let reg = tempfile::tempdir().unwrap();
    let spaces = Spaces::builder()
        .home(reg.path())
        .operator_display(Arc::new(cua_spaces::operator::NoDisplay))
        .build();
    let host: Arc<dyn HostEffects> = Arc::new(FakeHost::new().with_home(home.path()));
    let mut registry = ExportRegistry::new();
    registry.register(Box::new(Browser {
        host: host.clone(),
        profile: None,
    }));
    let b = DaemonBackend::new(spaces, Arc::new(AppSessions::from_registry(registry)))
        .with_host(host)
        .with_platform(Platform::MacOS);
    let inv = b.inventory("chrome", None).unwrap();
    assert_eq!(inv.app_display, "Google Chrome");
    let by = |d: &str| inv.domains.iter().find(|x| x.domain == d).unwrap().clone();
    let github = by("github.com");
    assert_eq!((github.cookies, github.session_cookies), (3, 2));
    assert!(github.signin, "user_session is a sign-in cookie");
    assert!(!by("doubleclick.net").signin, "a tracker keeps no sign-in");
    assert!(by("google.com").identity_provider);
    assert!(
        inv.notes.iter().all(|n| !n.contains("not listed")),
        "{:?}",
        inv.notes
    );
}

/// A teleport's own choice of saved passwords (`password_domains`) reads only
/// those sites' logins, apart from the sites whose cookies go; without it
/// the passwords follow the cookie sites.
#[test]
fn a_teleport_reads_only_the_passwords_of_the_sites_picked_for_them() {
    use cua_teleport::passwords::{encrypt_for_tests, write_login_data_for_tests};
    use cua_teleport::{HostOutput, Platform};
    const SAFE_STORAGE: &str = "synthetic-safe-storage";
    let home = tempfile::tempdir().unwrap();
    let platform = Platform::current();
    let profile = home
        .path()
        .join(cua_teleport::layout::chrome::user_data_dir_for(platform))
        .join("Default");
    let enc = |p: &str| match platform {
        Platform::MacOS => encrypt_for_tests(b"v10", SAFE_STORAGE.as_bytes(), 1003, p),
        _ => encrypt_for_tests(b"v10", b"peanuts", 1, p),
    };
    write_login_data_for_tests(
        &profile,
        &[
            ("https://github.com/", "octocat", enc("gh-pass")),
            ("https://bank.example/", "ada", enc("bank-pass")),
        ],
    )
    .unwrap();
    let host = Arc::new(FakeHost::new().with_home(home.path()).with_responder(|c| {
        if c.args.iter().any(|a| a == "-w") {
            Ok(HostOutput::ok(format!("{SAFE_STORAGE}\n").into_bytes()))
        } else {
            Ok(HostOutput::ok(b"    \"acct\"<blob>=\"Chrome\"\n".to_vec()))
        }
    }));
    // The in-memory browser exports (no real profile, no prompt); the saved
    // logins are read from the synthetic profile through the FakeHost.
    let (b, _reg) = backend();
    let b = b.with_host(host);
    let logins = |spec: &ImportSpec| -> Vec<String> {
        b.capture(spec)
            .unwrap()
            .iter()
            .filter(|c| c.meta.kind == cua_keyvault::ItemKind::Password)
            .map(|c| c.meta.key.clone())
            .collect()
    };
    let spec = ImportSpec {
        app: "chrome".into(),
        whole_app: true,
        confirm_passwords: true,
        passwords: true,
        domains: Some(vec!["github.com".into()]),
        ..Default::default()
    };
    assert_eq!(logins(&spec), ["octocat"], "the cookie sites' passwords");
    let picked = ImportSpec {
        password_domains: Some(vec!["bank.example".into()]),
        ..spec.clone()
    };
    assert_eq!(
        logins(&picked),
        ["ada"],
        "only the site picked for passwords"
    );
    let none = ImportSpec {
        passwords: false,
        ..picked.clone()
    };
    assert!(logins(&none).is_empty(), "not ticked: no password at all");
    // Every site unticked is no password, not every password.
    let no_site = ImportSpec {
        password_domains: Some(vec![]),
        ..picked
    };
    assert!(logins(&no_site).is_empty(), "no site picked for passwords");
    let no_cookie_site = ImportSpec {
        domains: Some(vec![]),
        ..spec.clone()
    };
    assert!(logins(&no_cookie_site).is_empty(), "no site picked at all");
    // No choice of sites is every site.
    let every = ImportSpec {
        domains: None,
        ..spec.clone()
    };
    assert_eq!(logins(&every).len(), 2);
    // Passwords alone: no file or cookie picked, and the capture still works.
    let only_passwords = ImportSpec {
        paths: Some(vec![]),
        ..spec
    };
    let out = b.capture(&only_passwords).unwrap();
    assert_eq!(out.len(), 1, "the picked password and nothing else");
    assert_eq!(out[0].meta.key, "octocat");
}

/// An app that marks nothing to send by default.
struct NothingByDefault(Arc<FakeHost>);

impl ExportProvider for NothingByDefault {
    fn id(&self) -> &str {
        "notes"
    }
    fn display_name(&self) -> &str {
        "Notes"
    }
    fn host(&self) -> &dyn HostEffects {
        self.0.as_ref()
    }
    fn platform_supported(&self, _platform: Platform) -> bool {
        true
    }
    fn matches(&self, app: &AppRef) -> bool {
        app.app_id == "notes"
    }
    fn app_ids(&self) -> &[&str] {
        &["notes"]
    }
    fn manifest(
        &self,
        _app: &AppRef,
        _window: Option<&WindowRef>,
        scope: TransferScope,
    ) -> cua_teleport::Result<TransferManifest> {
        Ok(TransferManifest {
            provider_id: "notes".into(),
            app_display_name: "Notes".into(),
            scope,
            items: vec![ManifestItem {
                label: "Private notes".into(),
                rel_path: "notes/private.db".into(),
                est_bytes: 10,
                count: None,
                count_noun: None,
                sensitive: true,
                default_checked: false,
            }],
            total_est_bytes: 10,
            notes: vec![],
        })
    }
    fn capture_selected(
        &self,
        _app: &AppRef,
        scope: TransferScope,
        _include: Option<&HashSet<String>>,
        out: &mut dyn Write,
    ) -> cua_teleport::Result<()> {
        let mut w = BundleWriter::new(out, "notes", "Notes", scope);
        w.add_bytes("notes/private.db", 0o600, b"private")?;
        w.finish()?;
        Ok(())
    }
}

/// Sensitive items an app leaves unchecked go only when the user picks them:
/// an import with no selection does not fall back to all of them.
#[test]
fn an_app_with_no_default_items_exports_nothing_unasked() {
    let reg = tempfile::tempdir().unwrap();
    let spaces = Spaces::builder()
        .home(reg.path())
        .operator_display(Arc::new(cua_spaces::operator::NoDisplay))
        .build();
    let mut registry = ExportRegistry::new();
    registry.register(Box::new(NothingByDefault(Arc::new(FakeHost::new()))));
    let b = DaemonBackend::new(spaces, Arc::new(AppSessions::from_registry(registry)));
    let unasked = ImportSpec {
        app: "notes".into(),
        whole_app: true,
        ..Default::default()
    };
    let e = b
        .capture(&unasked)
        .map(|c| c.len())
        .expect_err("nothing was picked");
    assert!(e.to_string().contains("pick the items"), "{e}");
    let picked = ImportSpec {
        paths: Some(vec!["notes/private.db".into()]),
        ..unasked
    };
    assert_eq!(b.capture(&picked).unwrap().len(), 1);
}

/// `--profile "Profile 1"` reaches the capture: the whole-app export reads
/// the named profile, not Default, and without a profile it reads Default.
#[test]
fn a_named_browser_profile_is_the_one_captured() {
    let (b, _reg) = backend();
    let b = b.with_profiled_sessions(Arc::new(|host, profile| {
        let mut registry = ExportRegistry::new();
        registry.register(Box::new(Browser {
            host,
            profile: Some(profile.to_string()),
        }));
        AppSessions::from_registry(registry)
    }));
    let files = |profile: Option<&str>| -> Vec<String> {
        let spec = ImportSpec {
            profile: profile.map(str::to_string),
            ..spec(&["Default/Bookmarks"])
        };
        b.capture(&spec)
            .unwrap()
            .iter()
            .filter(|c| c.meta.kind == ItemKind::File)
            .map(|c| {
                use base64::Engine as _;
                let rec: serde_json::Value = serde_json::from_str(&c.payload.record).unwrap();
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(rec["content"].as_str().unwrap())
                    .unwrap();
                String::from_utf8(bytes).unwrap()
            })
            .collect()
    };
    let default = files(None);
    let named = files(Some("Profile 1"));
    assert_eq!(default.len(), 1);
    assert_eq!(named.len(), 1);
    assert_ne!(default, named, "the named profile is not Default");
    assert!(!default[0].contains("Profile 1"), "{default:?}");
    assert!(named[0].contains("Profile 1"), "{named:?}");
}

/// The readiness check names the profiles (with the account of each and the
/// last used one), checks the profile a teleport would read without reading
/// any value, and says so when a profile has no sign-in data.
#[test]
fn readiness_lists_profiles_and_checks_the_chosen_one_without_reading_values() {
    use cua_keyvault::broker::Access;
    use cua_teleport::browser_cookies::{TestCookieRow, write_cookies_db_for_tests};
    let home = tempfile::tempdir().unwrap();
    let root = home
        .path()
        .join(cua_teleport::layout::chrome::user_data_dir_for(
            Platform::current(),
        ));
    for p in ["Default", "Profile 1"] {
        std::fs::create_dir_all(root.join(p)).unwrap();
        std::fs::write(root.join(p).join("Preferences"), "{}").unwrap();
    }
    write_cookies_db_for_tests(
        &root.join("Profile 1"),
        &[TestCookieRow {
            host_key: ".github.com",
            name: "user_session",
            encrypted_value: b"v10-not-decryptable".to_vec(),
            path: "/",
            expires_utc: 0,
            is_secure: true,
            is_httponly: true,
            samesite: 1,
        }],
    )
    .unwrap();
    std::fs::write(
        root.join("Local State"),
        r#"{"profile":{"last_used":"Profile 1","info_cache":{
            "Default":{"name":"Personal"},
            "Profile 1":{"name":"Work","user_name":"me@work.example"}}}}"#,
    )
    .unwrap();
    let reg = tempfile::tempdir().unwrap();
    let spaces = Spaces::builder()
        .home(reg.path())
        .operator_display(Arc::new(cua_spaces::operator::NoDisplay))
        .build();
    let host: Arc<dyn HostEffects> = Arc::new(FakeHost::new().with_home(home.path()));
    let mut registry = ExportRegistry::new();
    registry.register(Box::new(Browser {
        host: host.clone(),
        profile: None,
    }));
    let b = DaemonBackend::new(spaces, Arc::new(AppSessions::from_registry(registry)))
        .with_host(host)
        .with_platform(Platform::current());
    // No profile named: the last used one is checked; Default is what a
    // push reads without one.
    let r = b.readiness("chrome", None).unwrap();
    assert_eq!(r.profile.as_deref(), Some("Profile 1"));
    assert_eq!(r.default_profile.as_deref(), Some("Default"));
    assert_eq!(r.files.state, Access::Granted);
    assert!(!r.profile_empty);
    let names: Vec<(&str, &str, bool)> = r
        .profiles
        .iter()
        .map(|p| (p.dir.as_str(), p.name.as_str(), p.last_used))
        .collect();
    assert_eq!(
        names,
        [("Default", "Personal", false), ("Profile 1", "Work", true)]
    );
    assert_eq!(r.profiles[1].account.as_deref(), Some("me@work.example"));
    // A profile with no cookie store says so and lists the real ones.
    let r = b.readiness("chrome", Some("Default")).unwrap();
    assert!(r.profile_empty, "{r:?}");
    assert!(
        r.files.say.contains("Default") && r.files.say.contains("Profile 1"),
        "{r:?}"
    );
    // An app that has no profiles has nothing to report.
    let r = b.readiness("firefox", None).unwrap();
    assert_eq!(r.files.state, Access::Granted);
    assert!(r.profiles.is_empty());
}

/// A refused read reaches the person as the plain sentence, not as
/// "export session: ... Operation not permitted (os error 1)".
#[test]
fn a_privacy_refusal_in_a_capture_is_said_in_plain_words() {
    struct Refusing(Arc<dyn HostEffects>);
    impl ExportProvider for Refusing {
        fn id(&self) -> &str {
            "chrome"
        }
        fn display_name(&self) -> &str {
            "Google Chrome"
        }
        fn host(&self) -> &dyn HostEffects {
            self.0.as_ref()
        }
        fn platform_supported(&self, _: Platform) -> bool {
            true
        }
        fn matches(&self, app: &AppRef) -> bool {
            app.app_id == "chrome"
        }
        fn app_ids(&self) -> &[&str] {
            &["chrome"]
        }
        fn manifest(
            &self,
            _: &AppRef,
            _: Option<&WindowRef>,
            scope: TransferScope,
        ) -> cua_teleport::Result<TransferManifest> {
            Ok(TransferManifest {
                provider_id: "chrome".into(),
                app_display_name: "Google Chrome".into(),
                scope,
                items: vec![ManifestItem {
                    label: "Cookies".into(),
                    rel_path: "Default/Cookies".into(),
                    est_bytes: 1,
                    count: None,
                    count_noun: None,
                    sensitive: false,
                    default_checked: true,
                }],
                total_est_bytes: 1,
                notes: vec![],
            })
        }
        fn capture_selected(
            &self,
            _: &AppRef,
            _: TransferScope,
            _: Option<&HashSet<String>>,
            _: &mut dyn Write,
        ) -> cua_teleport::Result<()> {
            Err(cua_teleport::TeleportError::Provider(
                "copying Cookies failed: Operation not permitted (os error 1)".into(),
            ))
        }
    }
    let reg = tempfile::tempdir().unwrap();
    let spaces = Spaces::builder()
        .home(reg.path())
        .operator_display(Arc::new(cua_spaces::operator::NoDisplay))
        .build();
    let mut registry = ExportRegistry::new();
    registry.register(Box::new(Refusing(Arc::new(FakeHost::new()))));
    let b = DaemonBackend::new(spaces, Arc::new(AppSessions::from_registry(registry)));
    let err = b
        .capture(&spec(&["Default/Cookies"]))
        .unwrap_err()
        .to_string();
    assert!(err.contains("Full Disk Access"), "{err}");
    assert!(
        !err.contains("os error") && !err.contains("export session"),
        "{err}"
    );
}
