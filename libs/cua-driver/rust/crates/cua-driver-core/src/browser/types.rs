// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Plain values shared by the browser core and the platform crates.

use serde::{Deserialize, Serialize};

/// Window bounds in the device-independent pixels CDP reports.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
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
        [
            self.x - other.x,
            self.y - other.y,
            self.width - other.width,
            self.height - other.height,
        ]
        .iter()
        .all(|difference| difference.abs() <= 8.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserEngineFamily {
    Chromium,
    Gecko,
    Webkit,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserProcessRole {
    /// A browser that may hold a person's profile.
    StandaloneConsumer,
    /// An Electron app.
    EmbeddedApplication,
    /// A renderer, GPU or utility process.
    Helper,
    Unknown,
}

#[derive(Debug, Clone, Serialize)]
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
        let has = |word: &str| words.contains(&word);
        let product_kind = if electron_app || has("electron") {
            Electron
        } else if has("helium") {
            Helium
        } else if has("firefox") {
            Firefox
        } else if has("safari") {
            Safari
        } else if has("msedge") || has("edgemac") || has("edge") {
            MicrosoftEdge
        } else if has("brave") {
            Brave
        } else if has("vivaldi") {
            Vivaldi
        } else if has("opera") || has("operasoftware") {
            Opera
        } else if has("thebrowser") && has("dia") {
            Dia
        } else if has("arc") {
            Arc
        } else if has("chromium") {
            Chromium
        } else if has("chrome") {
            GoogleChrome
        } else {
            Other
        };
        let engine = match product_kind {
            Firefox => BrowserEngineFamily::Gecko,
            Safari => BrowserEngineFamily::Webkit,
            Other
                if !["thorium", "iridium", "yandex", "browserclaw"]
                    .iter()
                    .any(|w| has(w)) =>
            {
                BrowserEngineFamily::Unknown
            }
            _ => BrowserEngineFamily::Chromium,
        };
        let process_role = if args.iter().any(|arg| arg.starts_with("--type=")) {
            BrowserProcessRole::Helper
        } else {
            match product_kind {
                Electron => BrowserProcessRole::EmbeddedApplication,
                Firefox | Safari | Other => BrowserProcessRole::Unknown,
                _ => BrowserProcessRole::StandaloneConsumer,
            }
        };
        Self {
            engine,
            product_kind,
            process_role,
        }
    }

    /// Classify an executable on Linux or Windows by its file name. Several
    /// products call theirs `chrome`, so then the whole path decides.
    pub fn of_executable(executable: &std::path::Path, args: &[String]) -> Self {
        let path = executable.to_string_lossy().to_ascii_lowercase();
        let file = path.rsplit(['/', '\\']).next().unwrap_or_default();
        let generic = matches!(file, "chrome" | "chrome.exe");
        let identity = if generic { &path } else { file };
        Self::of(identity, is_electron_app_layout(executable), args)
    }

    pub fn is_browser(&self) -> bool {
        self.engine != BrowserEngineFamily::Unknown
    }

    pub fn supports_cdp(&self) -> bool {
        self.engine == BrowserEngineFamily::Chromium
    }
}

/// Whether `executable` sits in a packaged Electron app on Linux or Windows.
/// Such apps have their own names, but keep a JavaScript bundle next to the
/// executable and Chromium browsers have none.
pub fn is_electron_app_layout(executable: &std::path::Path) -> bool {
    executable.parent().is_some_and(|dir| {
        ["app.asar", "app/package.json", "default_app.asar"]
            .iter()
            .any(|bundle| dir.join("resources").join(bundle).is_file())
    })
}

/// A process as its operating system describes it.
#[derive(Debug, Clone)]
pub struct BrowserProcess {
    pub classification: BrowserClassification,
    pub args: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct NativeWindow {
    pub id: u64,
    pub title: String,
    pub bounds: Rect,
}

/// How a session may use a browser it is connected to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EndpointAccessClass {
    DriverOwned,
    ExistingProfileApproved,
    EmbeddedApplication,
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
