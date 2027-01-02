// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Native browser identities. Discovery and accessibility require an exact
//! name. Process classification can also recognize a product in a path.

use super::platform::{BrowserEngineFamily, BrowserProduct};

/// Identifying a browser never authorizes its profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BrowserIdentity {
    pub product: &'static str,
    pub family: BrowserEngineFamily,
    pub kind: BrowserProduct,
    aliases: &'static [&'static str],
    words: &'static [&'static str],
}

impl BrowserIdentity {
    pub fn is_chromium(self) -> bool {
        self.family == BrowserEngineFamily::Chromium
    }

    /// The product name and every known alias (bundle IDs, desktop file stems,
    /// display names). Used to check a browser against exclusion rules.
    pub fn all_names(self) -> impl Iterator<Item = &'static str> {
        std::iter::once(self.product).chain(self.aliases.iter().copied())
    }
}

const fn product(
    name: &'static str,
    family: BrowserEngineFamily,
    kind: BrowserProduct,
    aliases: &'static [&'static str],
    words: &'static [&'static str],
) -> BrowserIdentity {
    BrowserIdentity {
        product: name,
        family,
        kind,
        aliases,
        words,
    }
}

// More specific products precede the generic chrome or chromium binary a
// derivative may use. Words are for process paths only, never window titles.
const PRODUCTS: &[BrowserIdentity] = {
    use BrowserEngineFamily::Chromium as Blink;
    use BrowserEngineFamily::{Gecko, Webkit};
    use BrowserProduct::*;
    &[
        product(
            "helium",
            Blink,
            Helium,
            &[
                "net.imput.helium",
                "net.imput.helium.stable",
                "net.imput.helium.beta",
                "net.imput.helium.nightly",
                "net.imput.helium.dev",
                "helium-browser-bin",
                "helium browser",
                "helium-browser",
                "helium-beta",
                "helium-dev",
                "helium-bin",
                "helium-nightly",
                "helium beta",
                "helium nightly",
            ],
            &["helium"],
        ),
        product(
            "zen",
            Gecko,
            Other,
            &[
                "zen browser",
                "zen-beta",
                "zen-browser",
                "zen-bin",
                "zen twilight",
                "zen-twilight",
                "app.zen-browser.zen",
                "app.zen-browser.zen.twilight",
                "io.github.zen_browser.zen",
            ],
            &[],
        ),
        product(
            "firefox",
            Gecko,
            Firefox,
            &[
                "mozilla firefox",
                "firefox-bin",
                "firefox-esr",
                "firefox nightly",
                "firefox developer edition",
                "firefox-devedition",
                "firefox-developer-edition",
                "firefox_firefox",
                "firefox-nightly",
                "firefox beta",
                "org.mozilla.firefox",
                "org.mozilla.firefoxdeveloperedition",
                "org.mozilla.nightly",
                "org.mozilla.firefoxbeta",
            ],
            &["firefox"],
        ),
        product(
            "safari",
            Webkit,
            Safari,
            &[
                "com.apple.safari",
                "safari technology preview",
                "com.apple.safaritechnologypreview",
            ],
            &["safari", "safaritechnologypreview"],
        ),
        product(
            "orion",
            Webkit,
            Other,
            &["com.kagi.kagimac", "com.kagi.kagimac.rc", "orion rc"],
            &["orion"],
        ),
        product(
            "microsoft_edge",
            Blink,
            MicrosoftEdge,
            &[
                "edge",
                "msedge",
                "microsoft edge",
                "microsoft-edge",
                "microsoft-edge-stable",
                "microsoft-edge-beta",
                "microsoft-edge-dev",
                "microsoft edge beta",
                "microsoft edge dev",
                "microsoft edge canary",
                "com.microsoft.edge",
                "com.microsoft.edge.dev",
                "com.microsoft.edge.beta",
                "com.microsoft.edgemac",
                "com.microsoft.edgemac.beta",
                "com.microsoft.edgemac.dev",
                "com.microsoft.edgemac.canary",
            ],
            &["msedge", "edge", "edgemac"],
        ),
        product(
            "brave",
            Blink,
            Brave,
            &[
                "brave browser",
                "brave-browser",
                "brave-browser-stable",
                "brave-browser-beta",
                "brave-browser-dev",
                "com.brave.browser.dev",
                "brave-browser-nightly",
                "brave browser beta",
                "brave browser nightly",
                "com.brave.browser",
                "com.brave.browser.beta",
                "com.brave.browser.nightly",
            ],
            &["brave"],
        ),
        product(
            "vivaldi",
            Blink,
            Vivaldi,
            &[
                "vivaldi-bin",
                "vivaldi-stable",
                "vivaldi-snapshot",
                "com.vivaldi.vivaldi",
                "com.vivaldi.vivaldi.snapshot",
            ],
            &["vivaldi"],
        ),
        product(
            "opera",
            Blink,
            Opera,
            &[
                "opera gx",
                "opera-gx",
                "opera-stable",
                "opera-beta",
                "opera-developer",
                "com.operasoftware.opera",
                "com.operasoftware.operagx",
                "com.operasoftware.operanext",
                "com.operasoftware.operadeveloper",
                "com.opera.opera",
            ],
            &["opera", "operasoftware"],
        ),
        product(
            "dia",
            Blink,
            Dia,
            &["company.thebrowser.dia", "dia browser"],
            &[],
        ),
        product(
            "arc",
            Blink,
            Arc,
            &["company.thebrowser.browser", "arc browser"],
            &["arc"],
        ),
        product(
            "thorium",
            Blink,
            Other,
            &["thorium-browser", "org.chromium.thorium"],
            &["thorium"],
        ),
        product(
            "iridium",
            Blink,
            Other,
            &["iridium-browser", "org.chromium.iridium"],
            &["iridium"],
        ),
        product(
            "comet",
            Blink,
            Other,
            &[
                "ai.perplexity.comet",
                "com.perplexity.comet",
                "comet browser",
            ],
            &["comet"],
        ),
        product(
            "yandex",
            Blink,
            Other,
            &[
                "yandex browser",
                "yandex-browser",
                "yandex-browser-stable",
                "ru.yandex.desktop.yandex-browser",
            ],
            &["yandex"],
        ),
        product(
            "browserclaw",
            Blink,
            Other,
            &["browseros"],
            &["browserclaw"],
        ),
        product(
            "chromium",
            Blink,
            Chromium,
            &[
                "chromium-browser",
                "chromium web browser",
                "chromium-bin",
                "chromium-freeworld",
                "chromium_chromium",
                "org.chromium.chromium",
                "org.chromium.chromium-browser",
            ],
            &["chromium"],
        ),
        product(
            "google_chrome",
            Blink,
            GoogleChrome,
            &[
                "chrome",
                "google chrome",
                "google-chrome",
                "google-chrome-stable",
                "google-chrome-beta",
                "google-chrome-canary",
                "chrome beta",
                "chrome-stable",
                "chrome-beta",
                "chrome-dev",
                "chrome-unstable",
                "chrome-canary",
                "chrome dev",
                "chrome canary",
                "google-chrome-dev",
                "google-chrome-unstable",
                "google chrome beta",
                "google chrome dev",
                "google chrome canary",
                "google chrome for testing",
                "com.google.chrome",
                "com.google.chrome.beta",
                "com.google.chrome.dev",
                "com.google.chrome.canary",
                "com.google.chrome.fortesting",
            ],
            &["chrome"],
        ),
    ]
};

impl BrowserProduct {
    /// Recognize a complete native bundle ID, desktop file ID, process image
    /// basename or app name. Arbitrary substrings and Electron shells don't count.
    pub fn identify(raw: &str) -> Option<BrowserIdentity> {
        let lower = raw.trim().to_ascii_lowercase();
        let name = [".exe", ".desktop", ".app"]
            .iter()
            .find_map(|suffix| lower.strip_suffix(suffix))
            .unwrap_or(&lower);
        PRODUCTS
            .iter()
            .copied()
            .find(|p| p.product == name || p.aliases.contains(&name))
    }

    /// A generic Chrome image can be part of another Chromium distribution.
    /// Only use this evidence for the image itself, never for an arbitrary
    /// program that happens to have a browser in its path.
    pub fn chrome_distribution(executable: &str) -> Option<BrowserIdentity> {
        let mut path = executable.rsplit(['/', '\\']);
        let file = path.next()?;
        if !file.eq_ignore_ascii_case("chrome") && !file.eq_ignore_ascii_case("chrome.exe") {
            return None;
        }
        path.take(3)
            .filter_map(Self::identify)
            .find(|browser| browser.is_chromium())
    }
}

/// Resolve a browser identity directly from an executable path without going
/// through the lossy `BrowserProduct` enum. Returns `None` for unrecognized
/// executables (Electron shells, unknown programs). Callers that need
/// fail-closed semantics must treat `None` as excluded.
///
/// Canonicalizes symlinks when the path exists on disk. Dangling symlinks,
/// permission errors, and other I/O errors all return `None` (fail closed).
pub(crate) fn from_executable(path: &std::path::Path) -> Option<BrowserIdentity> {
    use std::path::Component;
    // Use symlink_metadata so dangling symlinks are detected (path.exists() follows
    // the link and returns false for dangling ones, hiding them from the check).
    let canonical;
    let resolved = match std::fs::symlink_metadata(path) {
        // Path exists (real file, directory, or dangling symlink): require canonicalization.
        // A dangling symlink makes canonicalize fail → fail closed with None.
        Ok(_) => match std::fs::canonicalize(path) {
            Ok(c) => {
                canonical = c;
                &canonical as &std::path::Path
            }
            Err(_) => return None,
        },
        // Path does not exist at all: allow matching against the literal string.
        // This is needed for cross-OS path matching in unit tests.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => path,
        // Permission error, symlink loop, or other I/O error: fail closed.
        Err(_) => return None,
    };
    let path_str = resolved.to_string_lossy();
    let path_lower = path_str.to_ascii_lowercase();
    let file_lower = path_lower.rsplit(['/', '\\']).next().unwrap_or_default();
    let stem = file_lower.strip_suffix(".exe").unwrap_or(file_lower);
    // For chrome/chrome.exe files, check the three nearest parent directories
    // only — using the full path causes false positives from ancestor dir names
    // (e.g. ~/arc/src/build/test/chrome would wrongly match Arc without this limit).
    if stem == "chrome" {
        return BrowserProduct::chrome_distribution(&path_lower);
    }
    // Try the file stem directly, but guard Dia: it shares its name with the
    // unrelated GNOME Dia diagram editor on Linux. Require the "thebrowser"
    // vendor component, matching the from_process guard. The .app bundle case
    // is handled by the tail-4 check below.
    let by_stem = BrowserProduct::identify(stem)
        .filter(|b| b.kind != BrowserProduct::Dia || path_lower.contains("thebrowser"));
    if by_stem.is_some() {
        return by_stem;
    }
    // On macOS, check the bundle name — but only when the path's final four
    // components are exactly <Name>.app / Contents / MacOS / <binary>.
    // Anything shorter, or with extra components after MacOS, must not match.
    let components: Vec<_> = resolved.components().collect();
    let n = components.len();
    if n >= 4 {
        if let (
            Component::Normal(bundle),
            Component::Normal(contents),
            Component::Normal(macos),
            Component::Normal(_binary),
        ) = (
            &components[n - 4],
            &components[n - 3],
            &components[n - 2],
            &components[n - 1],
        ) {
            let bundle_lower = bundle.to_str().unwrap_or("").to_ascii_lowercase();
            let contents_ok = contents
                .to_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("Contents"));
            let macos_ok = macos
                .to_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("MacOS"));
            if contents_ok && macos_ok {
                if let Some(stem) = bundle_lower.strip_suffix(".app") {
                    if let Some(id) = BrowserProduct::identify(stem) {
                        return Some(id);
                    }
                }
            }
        }
    }
    None
}

/// Some derivatives install a generic chrome binary. Prefer a specific
/// package or app identity. Do not inspect the title or browser command line.
pub(super) fn native(names: &[String], executable: Option<&str>) -> Option<BrowserIdentity> {
    use BrowserProduct::{Chromium, GoogleChrome};
    let mut matches = names
        .iter()
        .filter_map(|name| BrowserProduct::identify(name));
    let first = matches.next()?;
    if !matches!(first.kind, Chromium | GoogleChrome) {
        return Some(first);
    }
    let mut fallback = first;
    for browser in matches.filter(|b| b.is_chromium()) {
        match browser.kind {
            GoogleChrome => continue,
            Chromium => fallback = browser,
            _ => return Some(browser),
        }
    }
    executable
        .and_then(BrowserProduct::chrome_distribution)
        .or(Some(fallback))
}

pub(super) fn from_process(identity: &str, words: &[&str]) -> Option<BrowserIdentity> {
    // The Linux diagram editor also installs a binary named `dia`. Require
    // the vendor identity before assigning an existing-profile grant key.
    BrowserProduct::identify(identity)
        .filter(|b| b.kind != BrowserProduct::Dia || words.contains(&"thebrowser"))
        .or_else(|| {
            PRODUCTS.iter().copied().find(|p| {
                p.words.iter().any(|word| words.contains(word))
                    || p.aliases.iter().any(|alias| {
                        alias.contains('.')
                            && identity.split_whitespace().any(|part| part == *alias)
                    })
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use BrowserEngineFamily::*;

    #[test]
    fn native_identity_disambiguates_a_shared_process_image() {
        let chrome = String::from("chrome");
        let browser = native(&[chrome.clone(), "Helium".into()], None).unwrap();
        assert_eq!(browser.product, "helium");
        let browser = native(&[chrome], Some("/opt/Brave-Browser/Application/chrome")).unwrap();
        assert_eq!(browser.product, "brave");
        let browser = native(&["Chromium".into(), "net.imput.helium".into()], None).unwrap();
        assert_eq!(browser.product, "helium");
        assert!(from_process("dia", &["dia"]).is_none());
        assert!(native(&["editor".into()], Some("/home/brave/editor")).is_none());
    }

    #[test]
    fn from_executable_identifies_browsers_and_rejects_impostors() {
        let exec = |path: &str| from_executable(std::path::Path::new(path)).map(|id| id.product);

        // Known products by stem.
        assert_eq!(exec("comet"), Some("comet")); // Other-kind Chromium derivative
        assert_eq!(exec("orion"), Some("orion")); // Other-kind WebKit browser

        // Dia browser is only recognized with .app or thebrowser context.
        assert_eq!(
            exec("/Applications/Dia.app/Contents/MacOS/Dia"),
            Some("dia")
        );
        assert!(
            exec("/usr/bin/dia").is_none(),
            "/usr/bin/dia must not match Dia"
        );

        // Windows Chrome path: the user directory happens to be named "arc" but
        // it is at depth > 3 from chrome.exe, so it must not match Arc.
        assert_eq!(
            exec(r"C:\Users\arc\AppData\Local\Google\Chrome\Application\chrome.exe"),
            Some("google_chrome")
        );

        // Tail-only .app: only exact <Bundle>.app/Contents/MacOS/<binary> matches.
        assert!(
            exec("/tmp/Brave.app/anything/evil").is_none(),
            "non-macOS subpath must not match"
        );
        assert!(
            exec("/tmp/Brave.app/Contents/MacOS").is_none(),
            "path that ends at MacOS (no binary component) must not match"
        );
        assert!(
            exec("/tmp/Brave.app/Contents/MacOS/sub/evil").is_none(),
            "extra component after MacOS must not match"
        );
        assert!(
            exec("/tmp/Brave.app/Contents/MacOS/../evil").is_none(),
            "path-traversal after MacOS must not match"
        );

        // Dia stem guard: only thebrowser vendor context, not a bare .app ancestor.
        assert!(
            exec("/tmp/foo.app/dia").is_none(),
            "/tmp/foo.app/dia must not match Dia (no thebrowser component)"
        );

        // Unknown binary returns None.
        assert!(exec("/usr/bin/unknown-binary-xyz").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn from_executable_handles_symlinks_fail_closed() {
        let dir = tempfile::tempdir().unwrap();

        // Real symlink: resolves to a browser binary → identified.
        let real = dir.path().join("brave");
        std::fs::write(&real, "").unwrap();
        let link = dir.path().join("brave-link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(
            from_executable(&link).map(|id| id.product),
            Some("brave"),
            "real symlink to brave binary must be identified"
        );

        // Dangling symlink: named "google-chrome" so the test would fail if
        // `symlink_metadata` were reverted to `path.exists()` (the stem would
        // match before existence is checked). Target does not exist → None.
        let dangling = dir.path().join("google-chrome");
        let nowhere = dir.path().join("nonexistent-target");
        std::os::unix::fs::symlink(&nowhere, &dangling).unwrap();
        assert!(
            from_executable(&dangling).is_none(),
            "dangling symlink must return None (fail closed)"
        );
    }

    #[test]
    fn native_aliases_are_unique() {
        for product in PRODUCTS {
            for name in product.aliases.iter().copied().chain([product.product]) {
                assert_eq!(BrowserProduct::identify(name), Some(*product), "{name}");
            }
        }
        for (alias, product, family) in [
            ("net.imput.Helium", "helium", Chromium),
            ("Helium.exe", "helium", Chromium),
            ("com.apple.SafariTechnologyPreview", "safari", Webkit),
            ("com.google.Chrome.canary", "google_chrome", Chromium),
            ("google-chrome-unstable.desktop", "google_chrome", Chromium),
            ("com.microsoft.edgemac", "microsoft_edge", Chromium),
            ("company.thebrowser.Browser", "arc", Chromium),
            ("company.thebrowser.dia", "dia", Chromium),
            ("com.kagi.kagimac", "orion", Webkit),
            ("ai.perplexity.comet", "comet", Chromium),
            ("app.zen-browser.zen", "zen", Gecko),
            ("Firefox Developer Edition", "firefox", Gecko),
        ] {
            let found = BrowserProduct::identify(alias).unwrap();
            assert_eq!((found.product, found.family), (product, family));
        }
        for name in [
            "editor chrome",
            "edge-service",
            "org.gnome.dia",
            "electron",
            "helium-helper",
            "chrome_proxy.exe",
        ] {
            assert!(BrowserProduct::identify(name).is_none(), "{name}");
        }
    }
}
