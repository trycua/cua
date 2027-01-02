// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What only the operating system knows about browsers: where they are
//! installed, and which processes and windows are one.

use crate::process::ManagedChild;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;

/// A browser the driver started. Dropping it ends the browser.
pub trait BrowserChild: Send {
    /// How the process failed, or `None` while it runs. A launcher that
    /// handed off to another process and exited cleanly has not failed.
    fn failure(&mut self) -> Option<String>;
    /// The browser runs as `pid`, which is not the started process when that
    /// one handed over to another.
    fn ran_as(&mut self, _pid: i64) {}
    /// Ask the browser to exit, then wait briefly so it can save its profile.
    fn close(&mut self) {}
}

impl BrowserChild for ManagedChild {
    fn failure(&mut self) -> Option<String> {
        match self.try_wait() {
            Ok(None) => None,
            Ok(Some(status)) => Some(status.to_string()),
            Err(error) => Some(error.to_string()),
        }
    }

    #[cfg(unix)]
    fn close(&mut self) {
        // SAFETY: the child is unreaped, so its pid is still its own.
        unsafe { libc::kill(self.id() as i32, libc::SIGTERM) };
        for _ in 0..100 {
            if self.failure().is_some() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}

/// Facts about a process are `None` once it ended.
#[async_trait]
pub trait BrowserPlatform: Send + Sync {
    /// System-wide Chromium installations, preferred first.
    fn executables(&self) -> Vec<PathBuf>;

    /// The profile directory a product uses unless its command line names one.
    fn default_profile(&self, product: BrowserProduct) -> Option<PathBuf>;

    async fn process(&self, pid: i64) -> Option<BrowserProcess>;

    async fn process_fingerprint(&self, pid: i64) -> Option<ProcessFingerprint>;

    /// The top-level windows of `pid`.
    async fn windows(&self, pid: i64) -> Option<Vec<NativeWindow>>;

    /// Loopback TCP ports `pid` listens on.
    async fn listening_ports(&self, pid: i64) -> Vec<u16>;

    /// Start an isolated browser, without activating it where possible.
    fn launch(&self, mut command: Command) -> std::io::Result<Box<dyn BrowserChild>> {
        let owned = ManagedChild::builder().kill_with_owner().reap_on_drop();
        Ok(Box::new(owned.spawn(&mut command)?))
    }

    /// Whether `pid` carries the signature of `product`'s vendor. True where
    /// the product has no vendor signature to check.
    async fn vendor_signed(&self, _pid: i64, _product: BrowserProduct) -> bool {
        true
    }

    /// Whether trusted CDP input raises a standalone browser's window.
    fn input_activates(&self) -> bool {
        false
    }

    /// Whether the browser's own remote-debugging prompt would come up in
    /// front of the app the user is working in.
    fn prompt_activates(&self, _pid: i64) -> bool {
        false
    }
}

/// Window bounds in the device-independent pixels CDP reports.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    /// Absorbs the shadow and inset differences between the window server
    /// and Chromium.
    pub fn near(&self, other: &Rect) -> bool {
        let sides = |r: &Rect| [r.x, r.y, r.width, r.height];
        let mut pairs = sides(self).into_iter().zip(sides(other));
        pairs.all(|(a, b)| (a - b).abs() <= 8.0)
    }
}

#[derive(Debug, Clone)]
pub struct NativeWindow {
    pub id: u64,
    pub title: String,
    pub bounds: Rect,
}

/// Identifies one process instance, so a reused pid is noticed.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProcessFingerprint {
    pub pid: i64,
    /// Start time in platform units. Only equality matters.
    pub start_time: Option<u64>,
    pub executable: Option<String>,
}

impl ProcessFingerprint {
    /// Whether `other` is the same process instance. A start time known on
    /// one side only no longer proves it.
    pub fn matches(&self, other: &ProcessFingerprint) -> bool {
        self.pid == other.pid
            && self.start_time == other.start_time
            && (self.executable.is_none()
                || other.executable.is_none()
                || self.executable == other.executable)
    }
}

/// A process as its operating system describes it.
#[derive(Debug, Clone)]
pub struct BrowserProcess {
    pub classification: BrowserClassification,
    pub args: Vec<String>,
}

pub use cua_driver_contract::BrowserEngineFamily;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserProduct {
    GoogleChrome,
    Chromium,
    Helium,
    MicrosoftEdge,
    Brave,
    Vivaldi,
    Opera,
    Arc,
    Dia,
    Electron,
    Firefox,
    Safari,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserProcessRole {
    /// A browser that may hold a person's profile.
    StandaloneConsumer,
    /// An Electron app.
    EmbeddedApplication,
    /// A renderer, GPU or utility process.
    Helper,
    Unknown,
}

#[derive(Debug, Clone)]
pub struct BrowserClassification {
    pub engine: BrowserEngineFamily,
    pub product_kind: BrowserProduct,
    pub process_role: BrowserProcessRole,
}

impl BrowserClassification {
    /// Classify from process facts alone. `identity` is an executable path,
    /// or on macOS the app name and bundle id.
    pub fn of(identity: &str, electron_app: bool, args: &[String]) -> Self {
        use BrowserProduct::*;
        let identity = identity.to_ascii_lowercase();
        let words: Vec<_> = identity
            .split(|c: char| !c.is_ascii_alphanumeric())
            .collect();
        let (product_kind, engine) = if electron_app || words.contains(&"electron") {
            (Electron, BrowserEngineFamily::Chromium)
        } else if let Some(product) = super::products::from_process(&identity, &words) {
            (product.kind, product.family)
        } else {
            (Other, BrowserEngineFamily::Unknown)
        };
        let process_role = match product_kind {
            _ if args.iter().any(|arg| arg.starts_with("--type=")) => BrowserProcessRole::Helper,
            Electron => BrowserProcessRole::EmbeddedApplication,
            Firefox | Safari | Other => BrowserProcessRole::Unknown,
            _ => BrowserProcessRole::StandaloneConsumer,
        };
        Self {
            engine,
            product_kind,
            process_role,
        }
    }

    /// Classify an executable on Linux or Windows by its file name. Several
    /// products call theirs `chrome`, so then the nearby directory components decide.
    pub fn of_executable(executable: &Path, args: &[String]) -> Self {
        let path = executable.to_string_lossy().to_ascii_lowercase();
        let file = path.rsplit(['/', '\\']).next().unwrap_or_default();
        let generic = matches!(file, "chrome" | "chrome.exe");
        if generic {
            // Only check the three parent directory components to avoid false
            // positives from distant ancestor directories (e.g.
            // ~/arc/src/build/test/chrome must not match Arc).
            let electron = is_electron_app_layout(executable);
            let (product_kind, engine) = if electron {
                (BrowserProduct::Electron, BrowserEngineFamily::Chromium)
            } else if let Some(id) = BrowserProduct::chrome_distribution(&path) {
                (id.kind, id.family)
            } else {
                (BrowserProduct::GoogleChrome, BrowserEngineFamily::Chromium)
            };
            use BrowserProduct::*;
            let process_role = match product_kind {
                _ if args.iter().any(|arg| arg.starts_with("--type=")) => {
                    BrowserProcessRole::Helper
                }
                Electron => BrowserProcessRole::EmbeddedApplication,
                Firefox | Safari | Other => BrowserProcessRole::Unknown,
                _ => BrowserProcessRole::StandaloneConsumer,
            };
            return Self {
                engine,
                product_kind,
                process_role,
            };
        }
        Self::of(file, is_electron_app_layout(executable), args)
    }

    pub fn is_browser(&self) -> bool {
        self.engine != BrowserEngineFamily::Unknown
    }

    pub fn supports_cdp(&self) -> bool {
        self.engine == BrowserEngineFamily::Chromium
    }

    pub fn embedded(&self) -> bool {
        self.process_role == BrowserProcessRole::EmbeddedApplication
    }
}

/// Whether `executable` sits in a packaged Electron app on Linux or Windows.
/// Such apps have their own names, but keep a JavaScript bundle next to the
/// executable and Chromium browsers have none.
pub fn is_electron_app_layout(executable: &Path) -> bool {
    executable.parent().is_some_and(|dir| {
        ["app.asar", "app/package.json", "default_app.asar"]
            .iter()
            .any(|bundle| dir.join("resources").join(bundle).is_file())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn processes_classify_by_product_words() {
        use BrowserProcessRole::*;
        use BrowserProduct::*;
        for (identity, product, role) in [
            (
                "/opt/google/chrome/chrome",
                GoogleChrome,
                StandaloneConsumer,
            ),
            ("/usr/lib/chromium/chromium", Chromium, StandaloneConsumer),
            (
                r"C:\Program Files\Microsoft\Edge\msedge.exe",
                MicrosoftEdge,
                StandaloneConsumer,
            ),
            (
                "Microsoft Edge com.microsoft.edgemac",
                MicrosoftEdge,
                StandaloneConsumer,
            ),
            ("Brave Browser com.brave.Browser", Brave, StandaloneConsumer),
            ("Vivaldi com.vivaldi.Vivaldi", Vivaldi, StandaloneConsumer),
            ("Opera com.operasoftware.Opera", Opera, StandaloneConsumer),
            ("Helium net.imput.helium", Helium, StandaloneConsumer),
            ("Arc company.thebrowser.Browser", Arc, StandaloneConsumer),
            ("Dia company.thebrowser.dia", Dia, StandaloneConsumer),
            (
                "Electron com.github.Electron",
                Electron,
                EmbeddedApplication,
            ),
            ("Firefox org.mozilla.firefox", Firefox, Unknown),
            ("Safari com.apple.Safari", Safari, Unknown),
            ("/usr/bin/searchd", Other, Unknown),
            ("Dia Diagrams org.gnome.dia", Other, Unknown),
        ] {
            let class = BrowserClassification::of(identity, false, &[]);
            assert_eq!(
                (class.product_kind, class.process_role),
                (product, role),
                "{identity}"
            );
        }
        let renderer = ["--type=renderer".to_owned()];
        let class = BrowserClassification::of("/opt/google/chrome/chrome", false, &renderer);
        assert_eq!(class.process_role, Helper);
        assert!(!BrowserClassification::of("/usr/bin/gedit", false, &[]).is_browser());
    }

    #[test]
    fn a_shared_executable_name_is_told_apart_by_its_path() {
        let product = |path: &str| {
            BrowserClassification::of_executable(std::path::Path::new(path), &[]).product_kind
        };
        assert_eq!(product("/opt/helium/chrome"), BrowserProduct::Helium);
        assert_eq!(
            product("/opt/google/chrome/chrome"),
            BrowserProduct::GoogleChrome
        );
        // A folder name does not turn another program into a browser.
        assert_eq!(product("/home/me/chrome/notes"), BrowserProduct::Other);
    }

    #[test]
    fn chrome_helper_args_are_preserved_in_of_executable() {
        use BrowserProcessRole::*;
        let renderer = ["--type=renderer".to_owned()];
        let class = BrowserClassification::of_executable(
            std::path::Path::new("/opt/google/chrome/chrome"),
            &renderer,
        );
        assert_eq!(class.product_kind, BrowserProduct::GoogleChrome);
        assert_eq!(class.process_role, Helper);

        let gpu = ["--type=gpu-process".to_owned()];
        let class = BrowserClassification::of_executable(
            std::path::Path::new("/opt/google/chrome/chrome"),
            &gpu,
        );
        assert_eq!(class.process_role, Helper);

        // Without --type=, it is a standalone consumer.
        let class = BrowserClassification::of_executable(
            std::path::Path::new("/opt/google/chrome/chrome"),
            &[],
        );
        assert_eq!(class.process_role, StandaloneConsumer);
    }

    #[test]
    fn an_electron_app_is_known_by_its_bundle() {
        let app = tempfile::tempdir().unwrap();
        let executable = app.path().join("editor");
        assert!(!is_electron_app_layout(&executable));
        std::fs::create_dir(app.path().join("resources")).unwrap();
        std::fs::write(app.path().join("resources/app.asar"), "").unwrap();
        let class = BrowserClassification::of_executable(&executable, &[]);
        assert_eq!(class.product_kind, BrowserProduct::Electron);
        assert!(class.supports_cdp());
    }

    #[test]
    fn a_reused_pid_is_another_process() {
        let process = |start_time, executable: &str| ProcessFingerprint {
            pid: 4,
            start_time,
            executable: Some(executable.into()),
        };
        let known = process(Some(1), "/opt/chrome");
        assert!(known.matches(&known));
        assert!(!known.matches(&process(Some(2), "/opt/chrome")));
        assert!(!known.matches(&process(None, "/opt/chrome")));
        assert!(!known.matches(&process(Some(1), "/opt/other")));
    }
}
