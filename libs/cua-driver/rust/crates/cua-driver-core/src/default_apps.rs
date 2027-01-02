// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Native app discovery. Cache only the OS evidence. A host and two sessions
//! sharing that cache may have three different exclusion policies.

use crate::{
    os::{Launch, LaunchBy, Os, Refusal, RefusalCode},
    restrictions::{excluded_target, Exclusions},
    single_flight::SharedCall,
    CaptureFilter, DefaultApps, PreferredApp, PreferredAppSource,
};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

impl<B: crate::os::Os> crate::Session<B> {
    /// Read the permitted summary under the same authorization as list_apps.
    pub async fn default_apps(&self) -> Result<DefaultApps, crate::Refusal> {
        let result = self
            .run(cua_driver_contract::AppDiscoveryInput {
                defaults_only: Some(true),
            })
            .await?;
        Ok(result.default_apps.unwrap_or_default())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Category {
    Browser,
    Mail,
    Editor,
    Pdf,
    Terminal,
    Music,
    Chat,
    Notes,
}

/// Equivalent scheme or filename extension, MIME association, and category.
/// Platforms query their own handler database for these same six actions.
pub const HANDLERS: &[(&str, &str, Category)] = &[
    ("https", "x-scheme-handler/https", Category::Browser),
    ("mailto", "x-scheme-handler/mailto", Category::Mail),
    (".txt", "text/plain", Category::Editor),
    (".md", "text/markdown", Category::Editor),
    (".pdf", "application/pdf", Category::Pdf),
    (".mp3", "audio/mpeg", Category::Music),
];

/// One application across all its native roles. Keep every process and alias
/// together so a hidden running app cannot resurface through its file handler
/// or its installed copy. Only name and identifier can reach a client.
#[derive(Clone, Debug)]
pub struct Candidate {
    pub name: String,
    pub identifier: String,
    pub aliases: Vec<String>,
    pub pids: Vec<u32>,
    pub active: bool,
    pub category: Option<Category>,
    pub handlers: Vec<Category>,
    pub stock: bool,
}

impl Candidate {
    /// Check a display name before resolving an installed shortcut or bundle.
    pub fn recognizes(name: &str) -> bool {
        classify(name).is_some()
    }

    pub fn new(name: String, identifier: String) -> Self {
        let known = classify(&identifier).or_else(|| classify(&name));
        Self {
            name,
            identifier,
            aliases: Vec::new(),
            pids: Vec::new(),
            active: false,
            category: known.map(|(kind, _)| kind),
            handlers: Vec::new(),
            stock: known.is_some_and(|(_, stock)| stock),
        }
    }

    pub fn alias(&mut self, alias: String) {
        if let (None, Some((kind, stock))) = (self.category, classify(&alias)) {
            self.category = Some(kind);
            self.stock |= stock;
        }
        self.aliases.push(alias);
    }

    pub fn relevant(&self) -> bool {
        self.category.is_some() || !self.handlers.is_empty()
    }

    fn allowed(&self, filter: &CaptureFilter) -> bool {
        let valid =
            |s: &str| !s.trim().is_empty() && s.len() <= 512 && !s.chars().any(char::is_control);
        if !valid(&self.name) || !crate::capture_filter::valid_identifier(&self.identifier) {
            return false;
        }
        let names = [&self.identifier, &self.name]
            .into_iter()
            .chain(&self.aliases);
        !filter.excludes(self.pids.first().copied(), names.map(String::as_str))
            && !self
                .pids
                .iter()
                .any(|pid| filter.exclude_pids.contains(pid))
    }
}

/// Resolve permitted apps only. A real association wins even if it points to
/// a stock app. Without one, prefer a third-party app, then a stock fallback.
/// Foreground state and the stable native ID break ties within a tier.
pub fn select(candidates: &[Candidate], filter: &CaptureFilter) -> DefaultApps {
    select_checked(candidates, filter, |_| false)
}

/// A running application may have a package, helper or window identity that
/// isn't present in its desktop entry. Check those under the session policy,
/// and suppress alternate launchers for the same excluded process too.
pub(crate) fn select_checked(
    candidates: &[Candidate],
    filter: &CaptureFilter,
    excluded_process: impl Fn(u32) -> bool,
) -> DefaultApps {
    use Category::*;
    use PreferredAppSource::*;
    let mut denied = HashSet::new();
    let mut allowed = Vec::new();
    for app in candidates {
        if app.allowed(filter) && !app.pids.iter().copied().any(&excluded_process) {
            allowed.push(app);
        } else {
            denied.extend(app.pids.iter().copied());
        }
    }
    allowed.retain(|app| !app.pids.iter().any(|pid| denied.contains(pid)));
    let pick = |category| {
        allowed
            .iter()
            .filter_map(|app| {
                let running = !app.pids.is_empty();
                let source = if app.handlers.contains(&category) {
                    OsDefault
                } else if app.category != Some(category) {
                    return None;
                } else if running {
                    Running
                } else {
                    Installed
                };
                let rank = (
                    source != OsDefault,
                    app.stock,
                    !running,
                    !(running && app.active),
                    &app.identifier,
                );
                Some((rank, app, source))
            })
            .min_by_key(|(rank, _, _)| *rank)
            .map(|(_, app, source)| PreferredApp {
                name: app.name.clone(),
                identifier: app.identifier.clone(),
                source,
            })
    };
    DefaultApps {
        browser: pick(Browser),
        mail: pick(Mail),
        editor: pick(Editor),
        pdf: pick(Pdf),
        terminal: pick(Terminal),
        music: pick(Music),
        chat: pick(Chat),
        notes: pick(Notes),
    }
}

/// Resolve under the same policy as default_apps. A running or installed
/// alternative is a useful suggestion, never the authority to open a URL.
pub(crate) fn permitted<B: Os>(
    os: &B,
    candidates: &[Candidate],
    policy: Option<&Exclusions>,
) -> Result<DefaultApps, Refusal> {
    if let Some(policy) = policy {
        let apps = select_checked(candidates, &policy.filter, |pid| {
            policy.filter.excludes_target(os, pid, None)
        });
        policy.verify()?;
        Ok(apps)
    } else {
        Ok(select(candidates, &Default::default()))
    }
}

pub(crate) async fn browser_for_launch<B: Os>(
    os: &B,
    launch: &Launch,
    policy: Option<&Arc<Exclusions>>,
) -> Result<Option<PreferredApp>, Refusal> {
    let by = os.capabilities().launch_by;
    let named = launch.names_app();
    if launch.urls.is_empty() || named && (by == LaunchBy::Bundle || policy.is_none()) {
        return Ok(None);
    }
    // File paths and non-web protocols keep their platform-specific handlers.
    // Never forward a mixed or malformed batch to an unchecked web handler.
    let web = |s: &str| s != "about:blank" && crate::browser::is_valid_navigation_url(s);
    if !launch.urls.iter().all(|u| web(u)) {
        if policy.is_some()
            && launch.urls.iter().any(|s| {
                s.trim().split_once(':').is_some_and(|(scheme, _)| {
                    scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http")
                })
            })
        {
            return Err(excluded_target());
        }
        return Ok(None);
    }
    let os = os.clone();
    let policy = policy.cloned();
    let pending = crate::desktop_state::spawn_blocking(move || {
        if let Some(policy) = &policy {
            policy.verify()?;
        }
        let candidates = os.launch_app_candidates();
        let apps = permitted(&os, &candidates, policy.as_deref())?;
        let selected = apps
            .browser
            .filter(|app| app.source == PreferredAppSource::OsDefault);
        // Filtering may reveal a lower-ranked candidate. Do not treat it
        // as the handler for a request destined for a hidden application.
        if policy.is_some()
            && (selected.is_none() || select(&candidates, &Default::default()).browser != selected)
        {
            return Err(excluded_target());
        }
        // Linux and Windows hand URLs to a handler even for a named
        // launch. Check it under exclusions without changing that command.
        if named {
            return Ok(None);
        }
        if selected.is_none() && by == LaunchBy::Bundle {
            return Err(browser_unavailable());
        }
        // Platforms with a system URL opener can still delegate when the
        // association isn't discoverable and no exclusions were requested.
        Ok(selected)
    });
    tokio::time::timeout(Duration::from_secs(2), pending)
        .await
        .map_err(|_| browser_unavailable())?
        .map_err(Refusal::task)?
}

fn browser_unavailable() -> Refusal {
    Refusal::new(
        RefusalCode::FacilityUnavailable,
        "The OS default browser could not be verified.",
    )
    .reason("default_browser_unavailable")
}

/// Exact names and native identifiers for apps without reliable category
/// metadata. Avoid substring matches on an arbitrary process or shortcut.
fn classify(identity: &str) -> Option<(Category, bool)> {
    use Category::*;
    let lower = identity.to_ascii_lowercase();
    let key = lower.strip_suffix(".exe").unwrap_or(&lower);
    use crate::browser::BrowserProduct;
    if let Some(browser) = BrowserProduct::identify(key) {
        return Some((
            Browser,
            matches!(
                browser.kind,
                BrowserProduct::Safari | BrowserProduct::MicrosoftEdge
            ),
        ));
    }
    let kind = match key {
        "superhuman"
        | "mimestream"
        | "thunderbird"
        | "org.mozilla.thunderbird"
        | "outlook"
        | "microsoft outlook"
        | "spark"
        | "airmail"
        | "evolution" => Mail,
        "cursor"
        | "com.todesktop.230313mzl4w4u92"
        | "visual studio code"
        | "vs code"
        | "code"
        | "com.microsoft.vscode"
        | "vscodium"
        | "zed"
        | "dev.zed.zed"
        | "sublime text"
        | "sublime_text"
        | "sublime-text"
        | "notepad++"
        | "vim"
        | "neovim"
        | "emacs" => Editor,
        "acrobat"
        | "acrord32"
        | "adobe acrobat"
        | "adobe acrobat reader"
        | "skim"
        | "sumatrapdf"
        | "pdf expert"
        | "foxit pdf reader" => Pdf,
        "ghostty"
        | "com.mitchellh.ghostty"
        | "iterm"
        | "iterm2"
        | "com.googlecode.iterm2"
        | "warp"
        | "warp-terminal"
        | "wezterm"
        | "wezterm-gui"
        | "kitty"
        | "alacritty"
        | "hyper"
        | "tabby"
        | "rio"
        | "terminator" => Terminal,
        "spotify" | "com.spotify.client" | "tidal" | "youtube music" | "youtube-music" | "vlc"
        | "org.videolan.vlc" | "foobar2000" | "apple music" => Music,
        "slack"
        | "com.tinyspeck.slackmacgap"
        | "discord"
        | "telegram"
        | "telegram desktop"
        | "telegram-desktop"
        | "whatsapp"
        | "signal"
        | "teams"
        | "ms-teams"
        | "microsoft teams"
        | "element" => Chat,
        "obsidian" | "md.obsidian" | "notion" | "craft" | "bear" | "onenote"
        | "microsoft onenote" | "joplin" | "evernote" | "logseq" => Notes,
        "com.apple.mail" | "mail" | "olk" => return Some((Mail, true)),
        "com.apple.textedit"
        | "textedit"
        | "notepad"
        | "gedit"
        | "org.gnome.texteditor"
        | "gnome-text-editor"
        | "kate"
        | "org.kde.kate"
        | "mousepad" => return Some((Editor, true)),
        "com.apple.preview" | "preview" | "evince" | "org.gnome.evince" | "okular"
        | "org.kde.okular" => return Some((Pdf, true)),
        "com.apple.terminal" | "terminal" | "windowsterminal" | "windows terminal" | "xterm"
        | "gnome-terminal" | "org.gnome.terminal" | "org.gnome.console" | "org.gnome.ptyxis"
        | "konsole" | "org.kde.konsole" | "xfce4-terminal" => return Some((Terminal, true)),
        "com.apple.music" | "music" | "wmplayer" | "media player" | "rhythmbox" => {
            return Some((Music, true))
        }
        "com.apple.ichat" | "messages" => return Some((Chat, true)),
        "com.apple.notes" | "notes" | "sticky notes" => return Some((Notes, true)),
        _ => return None,
    };
    Some((kind, false))
}

/// A bounded, coalesced cache per native backend. A stalled provider keeps
/// its worker slot. Callers receive no hints on timeout and never wait for
/// filesystem or shell services on an async executor thread.
pub struct DiscoveryCache<K = ()> {
    cached: Mutex<Option<Snapshot<K>>>,
    pending: SharedCall<K, Arc<[Candidate]>>,
}

struct Snapshot<K> {
    key: K,
    at: Instant,
    apps: Arc<[Candidate]>,
}

impl<K: PartialEq + Clone + Send + Sync + 'static> DiscoveryCache<K> {
    pub const fn new() -> Self {
        Self {
            cached: Mutex::new(None),
            pending: SharedCall::new(),
        }
    }

    pub fn get(
        &'static self,
        key: K,
        read: impl FnOnce() -> Vec<Candidate> + Send + 'static,
    ) -> Arc<[Candidate]> {
        if let Some(snapshot) = self.cached.lock().unwrap().as_ref() {
            if snapshot.key == key && snapshot.at.elapsed() < Duration::from_secs(2) {
                return snapshot.apps.clone();
            }
        }
        self.pending
            .ask(
                key.clone(),
                "default-apps",
                Duration::from_millis(250),
                move || {
                    let apps: Arc<[Candidate]> = read().into();
                    *self.cached.lock().unwrap() = Some(Snapshot {
                        key,
                        at: Instant::now(),
                        apps: apps.clone(),
                    });
                    apps
                },
            )
            .unwrap_or_default()
    }
}

impl<K: PartialEq + Clone + Send + Sync + 'static> Default for DiscoveryCache<K> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use PreferredAppSource::*;

    #[test]
    fn handlers_win_then_running_third_party_then_installed_then_stock() {
        let mut stock = Candidate::new("Music".into(), "com.apple.Music".into());
        stock.pids.push(5);
        stock.handlers.push(Category::Music);
        let mut player = Candidate::new("Spotify".into(), "com.spotify.client".into());
        let mut active = Candidate::new("Tidal".into(), "tidal".into());
        player.pids.push(7);
        active.pids.push(9);
        active.active = true;
        let mut apps = [stock, player, active];
        let selected = |apps: &[Candidate]| {
            let app = select(apps, &CaptureFilter::default()).music.unwrap();
            (app.name, app.source)
        };
        assert_eq!(selected(&apps), ("Music".into(), OsDefault));
        apps[0].handlers.clear();
        assert_eq!(selected(&apps), ("Tidal".into(), Running));
        apps[2].pids.clear();
        assert_eq!(selected(&apps), ("Spotify".into(), Running));
        apps[1].pids.clear();
        assert_eq!(selected(&apps), ("Spotify".into(), Installed));
        assert_eq!(selected(&apps[..1]), ("Music".into(), Running));
    }

    #[test]
    fn reapply_exclusions_to_cached_aliases_and_alternate_launchers() {
        static CACHE: DiscoveryCache<u8> = DiscoveryCache::new();
        let apps = CACHE.get(1, || {
            let mut app = Candidate::new("Editor".into(), "custom.editor".into());
            app.pids.extend([1, 2]);
            app.alias("Private.exe".into());
            app.handlers.push(Category::Editor);
            let mut other = Candidate::new("Cursor".into(), "other-launcher".into());
            other.pids.push(2);
            vec![app, other]
        });
        assert_eq!(
            select(&apps, &CaptureFilter::default())
                .editor
                .unwrap()
                .source,
            OsDefault
        );
        let cached = CACHE.get(1, || panic!("warm call repeated native discovery"));
        assert!(Arc::ptr_eq(&cached, &apps));
        let filter = CaptureFilter {
            exclude_bundle_ids: vec!["private".into()],
            ..Default::default()
        };
        assert!(select(&cached, &filter).editor.is_none());
        assert!(CACHE.get(2, Vec::new).is_empty());
    }

    #[test]
    fn a_stalled_native_provider_returns_no_hints() {
        static CACHE: DiscoveryCache = DiscoveryCache::new();
        let (release, wait) = std::sync::mpsc::channel();
        let result = CACHE.get((), move || {
            let _ = wait.recv_timeout(Duration::from_secs(3));
            vec![Candidate::new("Ghostty".into(), "ghostty".into())]
        });
        assert!(result.is_empty());
        release.send(()).unwrap();
    }
}
