// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Optional standalone Chrome/Edge browser-tool E2E coverage.
//!
//! These rows use real installed browsers with a fresh driver-owned profile.
//! They are intentionally outside canonical `all`: maintainers dispatch them
//! on interactive desktops where the requested browser is installed.

use std::collections::HashSet;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine as _;
#[cfg(target_os = "macos")]
use cua_driver_testkit::ax::element_index_containing;
use cua_driver_testkit::e2e::{
    append_json_line, execute_case, recording_evidence, write_environment_from_env, CaseSpec,
    Delivery, DriverRoute, EnvironmentRecord, Evidence, Observation, OracleKind, RefusalCode,
    Scope, Targeting,
};
use cua_driver_testkit::observer::TargetWindow;
use cua_driver_testkit::sentinel::ForegroundSentinel;
use cua_driver_testkit::{spawn_in_job, BrowserFixtureServer, Driver, McpDriver, ToolResponse};
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message;

const FIXTURE_HTML: &str = include_str!("../../../../tests/fixtures/shared/web/index.html");
static STANDALONE_BROWSER_TEST_LOCK: Mutex<()> = Mutex::new(());

fn standalone_fixture_html() -> String {
    FIXTURE_HTML.to_owned()
}

/// A control that acts only for a focused page next to the fixture's plain
/// increment button. A background accessibility press reaches the document
/// while it is unfocused, so only the plain button reacts (#4243).
#[cfg(target_os = "macos")]
fn standalone_focus_gated_click_html() -> String {
    standalone_fixture_html().replace(
        "</body>",
        r#"<fieldset>
  <legend>focus-gated click</legend>
  <button id="standalone-focus-gated" data-cua-id="standalone-focus-gated">
    Activate focus-gated control
  </button>
  <span id="standalone-focus-gated-state" data-cua-id="standalone-focus-gated-state">
    activation=idle
  </span>
</fieldset>
<script>
  document.getElementById('standalone-focus-gated').addEventListener('click', () => {
    if (document.hasFocus()) {
      document.getElementById('standalone-focus-gated-state').textContent = 'activation=accepted';
    }
  });
</script>
</body>"#,
    )
}

/// The fixture page with every control hidden and a canvas over the lower 60%
/// of the viewport. The canvas has no accessibility element of its own; it
/// publishes each pointerdown's viewport point and the window's insets
/// around the viewport.
#[cfg(target_os = "macos")]
fn standalone_canvas_html() -> String {
    standalone_fixture_html().replace(
        "</body>",
        r#"<style>body > *:not(script):not(style) { visibility: hidden !important; }</style>
<canvas id="pixel-canvas"
        style="visibility:visible !important;position:fixed;left:0;top:40%;width:100vw;height:60vh"></canvas>
<span id="canvas-point" data-cua-id="canvas-point">canvas=idle</span>
<script>
  let canvasClicks = 0;
  document.getElementById('pixel-canvas').addEventListener('pointerdown', event => {
    canvasClicks += 1;
    document.getElementById('canvas-point').textContent =
      `canvas=${canvasClicks}:${event.clientX},${event.clientY}` +
      `@${outerWidth - innerWidth},${outerHeight - innerHeight}`;
  });
</script>
</body>"#,
    )
}

/// Three columns over the lower 60% of the viewport, every other control
/// hidden: an open list box of search results, an open date-picker dialog
/// whose day is a grid cell button, and a link in a plain list. Each one
/// publishes what it did; choosing a result or a day closes its popup.
#[cfg(target_os = "macos")]
fn standalone_web_popup_html() -> String {
    standalone_fixture_html().replace(
        "</body>",
        r#"<style>
  body > *:not(script):not(style) { visibility: hidden !important; }
  .popup-column { visibility: visible !important; position: fixed; top: 40%; bottom: 0;
                  width: 33vw; margin: 0; padding: 0; list-style: none; }
  .popup-fill { display: block; width: 100%; height: 100%; margin: 0; border: 0; }
  /* Keep the single grid cell as large as the calendar column. A block
     table leaves the row at its intrinsic size and the click hits AXTable. */
  #popup-calendar table { display: table; table-layout: fixed; border-spacing: 0; }
  #popup-calendar td { padding: 0; height: 100%; }
</style>
<div id="popup-results" class="popup-column" style="left:0" role="listbox"
     aria-label="Search results">
  <div id="popup-result-two" class="popup-fill" role="option" aria-selected="false"
       onclick="document.getElementById('popup-results').hidden = true;
                document.getElementById('popup-listbox-state').textContent = 'listbox=result-two'">
    Result two
  </div>
</div>
<div id="popup-calendar" class="popup-column" style="left:33vw" role="dialog"
     aria-label="Choose date">
  <table role="grid" class="popup-fill"><tr role="row"><td role="gridcell">
    <button class="popup-fill"
            onclick="document.getElementById('popup-calendar').hidden = true;
                     document.getElementById('popup-date-state').textContent = 'date=15'">15</button>
  </td></tr></table>
</div>
<ul class="popup-column" style="left:66vw">
  <li class="popup-fill"><a class="popup-fill" href="/fixture?plain=1"
     onclick="event.preventDefault();
              document.getElementById('popup-plain-state').textContent = 'plain=clicked'">Plain link</a></li>
</ul>
<span id="popup-listbox-state" data-cua-id="popup-listbox-state">listbox=open</span>
<span id="popup-date-state" data-cua-id="popup-date-state">date=open</span>
<span id="popup-plain-state" data-cua-id="popup-plain-state">plain=idle</span>
</body>"#,
    )
}

/// A `<select>` and a menu button (`aria-haspopup="menu"`) that draws its menu
/// in the page, opened on pointerdown or Down as Radix UI does. macOS Chromium
/// exposes both as `AXPopUpButton`. The page counts the menu's openings.
#[cfg(target_os = "macos")]
fn standalone_web_menu_button_html() -> String {
    standalone_fixture_html().replace(
        "</body>",
        r#"<select aria-label="Real select"><option>One</option><option>Two</option></select>
<button type="button" id="menu-button" aria-haspopup="menu" aria-expanded="false">Page actions</button>
<div id="page-menu" role="menu" hidden><div role="menuitem" tabindex="-1">First command</div></div>
<span id="menu-opened" data-cua-id="menu-opened">opened=0</span>
<script>
  const menuButton = document.getElementById('menu-button');
  const pageMenu = document.getElementById('page-menu');
  let menuOpened = 0;
  const toggleMenu = () => {
    pageMenu.hidden = !pageMenu.hidden;
    menuButton.setAttribute('aria-expanded', String(!pageMenu.hidden));
    if (!pageMenu.hidden) menuOpened += 1;
    document.getElementById('menu-opened').textContent =
      `opened=${menuOpened}` + (pageMenu.hidden ? ' closed' : '');
  };
  menuButton.addEventListener('pointerdown', event => {
    if (event.button === 0 && !event.ctrlKey) toggleMenu();
  });
  menuButton.addEventListener('keydown', event => {
    if (event.key === 'ArrowDown') { event.preventDefault(); toggleMenu(); }
  });
</script>
</body>"#,
    )
}

/// Two links over the lower 60% of the viewport, every other control hidden.
/// The left one changes the hash and the right one calls `history.pushState`,
/// so each click is a same-document navigation. The page counts the routes it
/// reached and compares the click's time with its own start. `route-load` is
/// new in every document, so a reload after a renderer crash shows.
#[cfg(target_os = "macos")]
fn standalone_route_change_html() -> String {
    standalone_fixture_html().replace(
        "</body>",
        r##"<style>
  body > *:not(script):not(style) { visibility: hidden !important; }
  .route-link { visibility: visible !important; position: fixed; top: 40%; bottom: 0; width: 50vw; }
</style>
<a id="route-hash" class="route-link" style="left:0" href="#">Hash route</a>
<a id="route-push" class="route-link" style="left:50vw" href="/fixture?unreached=1">Pushed route</a>
<span id="route-load" data-cua-id="route-load"></span>
<span id="route-state" data-cua-id="route-state">routes=0</span>
<script>
  const routeStart = performance.now();
  let routes = 0;
  let clickTime = '';
  document.getElementById('route-load').textContent = `load=${crypto.randomUUID()}`;
  const reached = kind => {
    routes += 1;
    document.getElementById('route-state').textContent = `routes=${routes} ${kind} ${clickTime}`;
  };
  const timeClick = event => {
    clickTime = event.timeStamp > routeStart ? 'current' : 'older-than-page';
  };
  document.getElementById('route-hash').addEventListener('click', event => {
    timeClick(event);
    event.currentTarget.setAttribute('href', `#route-${routes + 1}`);
  });
  window.addEventListener('hashchange', () => reached('hash'));
  document.getElementById('route-push').addEventListener('click', event => {
    event.preventDefault();
    timeClick(event);
    history.pushState({}, '', `/fixture?route=${routes + 1}`);
    reached('push');
  });
</script>
</body>"##,
    )
}

#[cfg(target_os = "macos")]
fn standalone_generic_type_text_html() -> String {
    standalone_fixture_html().replace(
        r#"<main class="harness-grid">"#,
        r#"<div id="generic-long-editor" data-cua-id="generic-long-editor"
     aria-label="generic-long-editor" contenteditable="true"
     autocapitalize="off" autocorrect="off" spellcheck="false"
     style="min-height:2em;border:1px solid #888;padding:4px"></div>
<main class="harness-grid">"#,
    )
}

/// Sanitized fixture for browser-owned permission chrome. The page contains no
/// origin names, prompt copy, or user choices; it records only lifecycle state.
/// A fresh Chromium profile should keep the returned promise pending while its
/// browser-owned notification permission bubble is visible.
fn standalone_browser_permission_prompt_html() -> String {
    standalone_fixture_html().replace(
        "</body>",
        r#"<fieldset style="position:fixed;left:16px;top:120px;z-index:10000;background:white">
  <legend elementtiming="standalone-browser-permission">browser-owned permission</legend>
  <button id="standalone-browser-permission" data-cua-id="standalone-browser-permission"
          aria-label="Request browser permission">Request browser permission</button>
  <span id="standalone-browser-permission-state"
        data-cua-id="standalone-browser-permission-state"
        style="display:none">permission=idle</span>
  <span data-cua-id="standalone-browser-permission-paint" style="display:none">paint=pending</span>
</fieldset>
<script>
  // Chromium reports an element's first paint only after its frame is on screen.
  new PerformanceObserver(() => {
    document.querySelector('[data-cua-id="standalone-browser-permission-paint"]')
      .textContent = 'paint=presented';
  }).observe({ type: 'element', buffered: true });
  document.getElementById('standalone-browser-permission').addEventListener('click', () => {
    const state = document.getElementById('standalone-browser-permission-state');
    state.textContent = 'permission=requested';
    Notification.requestPermission().then(result => {
      state.textContent = `permission=resolved:${result}`;
    }, () => {
      state.textContent = 'permission=error';
    });
  });
</script>
</body>"#,
    )
}

#[derive(Clone, Debug)]
struct BrowserSpec {
    name: String,
    executable: PathBuf,
}

const SUPPORTED_BROWSER_PRODUCTS: &[&str] = &["chrome", "chromium", "edge", "brave", "helium"];

fn parse_browser_products(raw: &str) -> Result<Vec<String>, String> {
    let mut products = Vec::new();
    for product in raw
        .split(',')
        .map(str::trim)
        .filter(|product| !product.is_empty())
    {
        let product = product.to_ascii_lowercase();
        if !SUPPORTED_BROWSER_PRODUCTS.contains(&product.as_str()) {
            return Err(format!(
                "unsupported browser product {product:?}; expected one of {}",
                SUPPORTED_BROWSER_PRODUCTS.join(", ")
            ));
        }
        if products.contains(&product) {
            return Err(format!("duplicate browser product {product:?}"));
        }
        products.push(product);
    }
    if products.is_empty() {
        return Err("at least one browser product is required".to_owned());
    }
    Ok(products)
}

fn requested_browser_products() -> Option<Vec<String>> {
    let raw = std::env::var("CUA_E2E_BROWSER_PRODUCTS").ok()?;
    Some(
        parse_browser_products(&raw)
            .unwrap_or_else(|error| panic!("invalid CUA_E2E_BROWSER_PRODUCTS={raw:?}: {error}")),
    )
}

fn dedupe_browser_products(browsers: Vec<BrowserSpec>) -> Vec<BrowserSpec> {
    browsers.into_iter().fold(Vec::new(), |mut unique, spec| {
        if !unique
            .iter()
            .any(|existing: &BrowserSpec| existing.name == spec.name)
        {
            unique.push(spec);
        }
        unique
    })
}

#[test]
fn browser_product_selection_is_ordered_and_strict() {
    assert_eq!(
        parse_browser_products("Edge, chrome,chromium").unwrap(),
        ["edge", "chrome", "chromium"]
    );
    assert_eq!(parse_browser_products("helium").unwrap(), ["helium"]);
    assert!(parse_browser_products("").is_err());
    assert!(parse_browser_products("chrome,chrome").is_err());
    assert!(parse_browser_products("firefox").is_err());
    assert_eq!(parse_browser_products("brave").unwrap(), ["brave"]);

    let deduped = dedupe_browser_products(vec![
        BrowserSpec {
            name: "chromium".to_owned(),
            executable: PathBuf::from("/first/chromium"),
        },
        BrowserSpec {
            name: "edge".to_owned(),
            executable: PathBuf::from("/edge"),
        },
        BrowserSpec {
            name: "chromium".to_owned(),
            executable: PathBuf::from("/second/chromium"),
        },
    ]);
    assert_eq!(deduped.len(), 2);
    assert_eq!(deduped[0].executable, PathBuf::from("/first/chromium"));
}

fn select_browser_products(
    mut browsers: Vec<BrowserSpec>,
    prefer_chrome_over_chromium: bool,
) -> Vec<BrowserSpec> {
    if let Some(requested) = requested_browser_products() {
        let missing = requested
            .iter()
            .filter(|product| !browsers.iter().any(|spec| &spec.name == *product))
            .cloned()
            .collect::<Vec<_>>();
        assert!(
            missing.is_empty(),
            "requested standalone browser products were not found: {}",
            missing.join(", ")
        );
        browsers.retain(|spec| requested.contains(&spec.name));
        browsers.sort_by_key(|spec| {
            requested
                .iter()
                .position(|product| product == &spec.name)
                .unwrap_or(usize::MAX)
        });
    } else {
        // Helium is an explicit compatibility lane until its complete matrix
        // is certified. Keep default Chrome/Edge selection stable.
        browsers.retain(|spec| spec.name != "helium");
        if prefer_chrome_over_chromium && browsers.iter().any(|spec| spec.name == "chrome") {
            browsers.retain(|spec| spec.name != "chromium");
        }
    }
    // A distro may expose one browser installation through several wrappers
    // (for example /usr/bin/chromium-browser and /snap/bin/chromium). The
    // certification matrix is product-scoped, so keep the first viable
    // executable for each requested product instead of reporting duplicates.
    dedupe_browser_products(browsers)
}

struct BrowserFixture {
    driver: McpDriver,
    server: BrowserFixtureServer,
    _profile: tempfile::TempDir,
    cdp_port: u16,
    pid: u32,
    window_id: u64,
}

fn browser_specs() -> Vec<BrowserSpec> {
    if let Some(path) = std::env::var_os("CUA_E2E_BROWSER_BIN") {
        let executable = PathBuf::from(path);
        assert!(
            executable.is_file(),
            "CUA_E2E_BROWSER_BIN is not a file: {}",
            executable.display()
        );
        let name = std::env::var("CUA_E2E_BROWSER_NAME")
            .unwrap_or_else(|_| "chromium".to_owned())
            .to_ascii_lowercase();
        return select_browser_products(vec![BrowserSpec { name, executable }], false);
    }

    #[cfg(target_os = "macos")]
    {
        let home = PathBuf::from(std::env::var_os("HOME").expect("HOME"));
        select_browser_products(
            [
                (
                    "helium",
                    PathBuf::from("/Applications/Helium.app/Contents/MacOS/Helium"),
                ),
                (
                    "helium",
                    home.join("Applications/Helium.app/Contents/MacOS/Helium"),
                ),
                (
                    "chrome",
                    PathBuf::from("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
                ),
                (
                    "chrome",
                    home.join("Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
                ),
                (
                    "edge",
                    PathBuf::from("/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge"),
                ),
                (
                    "edge",
                    home.join("Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge"),
                ),
                (
                    "brave",
                    PathBuf::from("/Applications/Brave Browser.app/Contents/MacOS/Brave Browser"),
                ),
                (
                    "brave",
                    home.join("Applications/Brave Browser.app/Contents/MacOS/Brave Browser"),
                ),
            ]
            .into_iter()
            .filter(|(_, executable)| executable.is_file())
            .map(|(name, executable)| BrowserSpec {
                name: name.to_owned(),
                executable,
            })
            .collect(),
            false,
        )
    }
    #[cfg(target_os = "linux")]
    {
        let mut candidates = vec![
            ("helium", PathBuf::from("/usr/bin/helium")),
            ("helium", PathBuf::from("/usr/bin/helium-browser")),
            ("helium", PathBuf::from("/opt/helium/helium")),
            ("helium", PathBuf::from("/opt/helium-browser-bin/helium")),
            ("chrome", PathBuf::from("/usr/bin/google-chrome")),
            ("chromium", PathBuf::from("/usr/bin/chromium")),
            ("chromium", PathBuf::from("/usr/bin/chromium-browser")),
            ("edge", PathBuf::from("/usr/bin/microsoft-edge")),
            ("edge", PathBuf::from("/usr/bin/microsoft-edge-stable")),
            ("brave", PathBuf::from("/usr/bin/brave-browser")),
            ("brave", PathBuf::from("/usr/bin/brave-browser-stable")),
        ];
        if let Some(path) = std::env::var_os("PATH") {
            for (name, executable_name) in [
                ("helium", "helium"),
                ("helium", "helium-browser"),
                ("chrome", "google-chrome"),
                ("chromium", "chromium"),
                ("chromium", "chromium-browser"),
                ("edge", "microsoft-edge"),
                ("edge", "microsoft-edge-stable"),
                ("brave", "brave-browser"),
                ("brave", "brave-browser-stable"),
            ] {
                if let Some(executable) = std::env::split_paths(&path)
                    .map(|directory| directory.join(executable_name))
                    .find(|candidate| candidate.is_file())
                {
                    candidates.push((name, executable));
                }
            }
        }
        let browsers = candidates
            .into_iter()
            .filter(|(_, executable)| executable.is_file())
            .map(|(name, executable)| {
                let identity =
                    std::fs::canonicalize(&executable).unwrap_or_else(|_| executable.clone());
                (name, executable, identity)
            })
            .fold(Vec::new(), |mut entries, (name, executable, identity)| {
                if !entries
                    .iter()
                    .any(|(_, existing_identity): &(BrowserSpec, PathBuf)| {
                        *existing_identity == identity
                    })
                {
                    entries.push((
                        BrowserSpec {
                            name: name.to_owned(),
                            executable,
                        },
                        identity,
                    ));
                }
                entries
            })
            .into_iter()
            .map(|(spec, _)| spec)
            .collect::<Vec<_>>();
        select_browser_products(browsers, true)
    }
    #[cfg(target_os = "windows")]
    {
        let program_files = std::env::var_os("ProgramFiles")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
        let program_files_x86 = std::env::var_os("ProgramFiles(x86)")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Program Files (x86)"));
        let local_app_data = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_default();
        select_browser_products(
            [
                (
                    "chrome",
                    program_files.join(r"Google\Chrome\Application\chrome.exe"),
                ),
                (
                    "chrome",
                    program_files_x86.join(r"Google\Chrome\Application\chrome.exe"),
                ),
                (
                    "chrome",
                    local_app_data.join(r"Google\Chrome\Application\chrome.exe"),
                ),
                (
                    "edge",
                    program_files_x86.join(r"Microsoft\Edge\Application\msedge.exe"),
                ),
                (
                    "edge",
                    program_files.join(r"Microsoft\Edge\Application\msedge.exe"),
                ),
                (
                    "brave",
                    program_files.join(r"BraveSoftware\Brave-Browser\Application\brave.exe"),
                ),
                (
                    "brave",
                    program_files_x86.join(r"BraveSoftware\Brave-Browser\Application\brave.exe"),
                ),
                (
                    "brave",
                    local_app_data.join(r"BraveSoftware\Brave-Browser\Application\brave.exe"),
                ),
            ]
            .into_iter()
            .filter(|(_, executable)| executable.is_file())
            .map(|(name, executable)| BrowserSpec {
                name: name.to_owned(),
                executable,
            })
            .collect(),
            false,
        )
    }
}

fn allocate_loopback_port() -> u16 {
    std::net::TcpListener::bind(("127.0.0.1", 0))
        .and_then(|listener| listener.local_addr())
        .expect("allocate standalone browser CDP port")
        .port()
}

fn browser_http_json(port: u16, path: &str) -> Result<serde_json::Value, String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .map_err(|error| format!("connect to harness CDP endpoint {port}: {error}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|error| format!("set CDP HTTP read timeout: {error}"))?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    )
    .map_err(|error| format!("request harness CDP endpoint {path}: {error}"))?;
    read_browser_http_json(stream)
        .map_err(|error| format!("read harness CDP endpoint {path}: {error}"))
}

fn read_browser_http_json(stream: impl Read) -> io::Result<serde_json::Value> {
    // Chromium can keep a discovery connection open despite Connection: close.
    // Waiting for EOF then costs a full socket timeout on every /json/list poll.
    let mut reader = BufReader::new(stream);
    let mut length = None;
    for line in reader.by_ref().lines() {
        let line = line?;
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = Some(value.trim().parse::<u64>().map_err(io::Error::other)?);
            }
        }
    }
    let mut body = Vec::new();
    let mut payload = reader.take(length.unwrap_or(u64::MAX));
    match payload.read_to_end(&mut body) {
        Ok(_) if length.is_some() && payload.limit() != 0 => {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        // Keep the old timeout fallback only for responses without a length.
        Err(e)
            if length.is_none()
                && matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
        Err(e) => return Err(e),
        Ok(_) => {}
    }
    serde_json::from_slice(&body).map_err(io::Error::other)
}

#[test]
fn browser_discovery_finishes_at_content_length_without_waiting_for_eof() {
    struct StillOpen;
    impl Read for StillOpen {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            panic!("read past the complete CDP response")
        }
    }

    let headers = b"HTTP/1.1 200 OK\r\nContent-Length:2\r\n\r\n";
    let response = headers.as_slice().chain(b"[]".as_slice()).chain(StillOpen);
    assert_eq!(
        read_browser_http_json(response).unwrap(),
        serde_json::json!([])
    );
    let truncated = b"HTTP/1.1 200 OK\r\ncontent-length: 3\r\n\r\n[]";
    assert_eq!(
        read_browser_http_json(truncated.as_slice())
            .unwrap_err()
            .kind(),
        io::ErrorKind::UnexpectedEof
    );

    let closed = b"HTTP/1.0 200 OK\r\n\r\n{}";
    assert_eq!(
        read_browser_http_json(closed.as_slice()).unwrap(),
        serde_json::json!({})
    );
}

fn browser_endpoint_url(port: u16) -> String {
    let body = browser_http_json(port, "/json/version")
        .unwrap_or_else(|error| panic!("read harness CDP version: {error}"));
    body["webSocketDebuggerUrl"]
        .as_str()
        .expect("browser websocket URL")
        .to_owned()
}

fn wait_for_browser_endpoint(port: u16) {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let error = match browser_http_json(port, "/json/version") {
            Ok(body) if body["webSocketDebuggerUrl"].is_string() => return,
            Ok(body) => format!("missing browser websocket URL: {body}"),
            Err(error) => error,
        };
        assert!(
            Instant::now() < deadline,
            "standalone browser never exposed its harness CDP endpoint: {error}"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

fn record_browser_provenance(spec: &BrowserSpec, port: u16) {
    let Some(path) = std::env::var_os("CUA_E2E_BROWSER_PROVENANCE_FILE") else {
        return;
    };
    let version = browser_http_json(port, "/json/version")
        .unwrap_or_else(|error| panic!("read browser provenance: {error}"));
    let record = serde_json::json!({
        "schema": "cua-driver-browser-provenance-v1",
        "source_sha": std::env::var("CUA_E2E_SOURCE_SHA").ok(),
        "product": spec.name,
        "browser": version.get("Browser"),
        "protocol_version": version.get("Protocol-Version"),
        "user_agent": version.get("User-Agent"),
    });
    append_json_line(Path::new(&path), &record)
        .unwrap_or_else(|error| panic!("write browser provenance: {error}"));
}

fn harness_cdp_call_at_url(
    ws_url: &str,
    method: &str,
    params: serde_json::Value,
) -> serde_json::Value {
    let ws_url = ws_url.to_owned();
    let method = method.to_owned();
    tokio::runtime::Runtime::new()
        .expect("create harness CDP runtime")
        .block_on(async move {
            let (mut socket, _) = tokio_tungstenite::connect_async(&ws_url)
                .await
                .expect("connect harness browser websocket");
            socket
                .send(Message::Text(
                    serde_json::json!({"id": 1, "method": method, "params": params}).to_string(),
                ))
                .await
                .expect("send harness CDP command");
            while let Some(frame) = socket.next().await {
                let frame = frame.expect("read harness CDP frame");
                let Message::Text(text) = frame else {
                    continue;
                };
                let value: serde_json::Value =
                    serde_json::from_str(&text).expect("parse harness CDP response");
                if value["id"] == 1 {
                    assert!(value.get("error").is_none(), "CDP {method}: {value}");
                    return value["result"].clone();
                }
            }
            panic!("browser websocket closed before CDP {method} replied")
        })
}

fn harness_cdp_call(port: u16, method: &str, params: serde_json::Value) -> serde_json::Value {
    harness_cdp_call_at_url(&browser_endpoint_url(port), method, params)
}

fn navigate_initial_page(port: u16, server: &BrowserFixtureServer) {
    let url = server.page_url();
    wait_for_browser_endpoint(port);
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut last_error = None;
    let mut last_navigate = None;
    loop {
        // A freshly launched browser's DevTools HTTP server can stall or
        // drop one request while it finishes first-run setup (seen on Windows
        // Edge). Retry inside the same bounded deadline instead of failing the
        // case on a single transient read.
        let targets = match browser_http_json(port, "/json/list") {
            Ok(targets) => targets,
            Err(error) => {
                assert!(
                    Instant::now() < deadline,
                    "read harness CDP targets: {error}"
                );
                thread::sleep(Duration::from_millis(250));
                continue;
            }
        };
        let pages = targets
            .as_array()
            .into_iter()
            .flatten()
            .filter(|target| target["type"] == "page")
            .collect::<Vec<_>>();
        assert!(
            pages.len() <= 1,
            "fresh standalone browser exposed multiple page targets before fixture setup: {targets}"
        );
        if pages.first().is_some_and(|target| target["url"] == url)
            && server.contains("WEB_HARNESS_MARKER_v1")
        {
            return;
        }
        if let Some(ws_url) = pages
            .first()
            .and_then(|target| target["webSocketDebuggerUrl"].as_str())
            .filter(|_| {
                last_navigate
                    .is_none_or(|issued: Instant| issued.elapsed() >= Duration::from_secs(2))
            })
        {
            let navigated =
                harness_cdp_call_at_url(ws_url, "Page.navigate", serde_json::json!({"url": url}));
            last_navigate = Some(Instant::now());
            last_error = Some(if navigated.get("errorText").is_some() {
                navigated
            } else {
                serde_json::json!({"status": "acknowledged; waiting for target URL commit"})
            });
        }
        assert!(
            Instant::now() < deadline,
            "initial fixture navigation did not commit on the fresh page target: {}; targets={targets}",
            last_error
                .as_ref()
                .map_or_else(|| "no page target".to_owned(), serde_json::Value::to_string)
        );
        thread::sleep(Duration::from_millis(100));
    }
}

fn cdp_target_for_url(port: u16, url: &str) -> String {
    harness_cdp_call(port, "Target.getTargets", serde_json::json!({}))["targetInfos"]
        .as_array()
        .and_then(|targets| {
            targets
                .iter()
                .find(|target| target["type"] == "page" && target["url"] == url)
        })
        .and_then(|target| target["targetId"].as_str())
        .unwrap_or_else(|| panic!("no CDP page target for {url}"))
        .to_owned()
}

fn cdp_page_websocket_for_url(port: u16, url: &str) -> String {
    let targets = browser_http_json(port, "/json/list")
        .unwrap_or_else(|error| panic!("read harness CDP targets: {error}"));
    targets
        .as_array()
        .into_iter()
        .flatten()
        .find(|target| target["type"] == "page" && target["url"] == url)
        .and_then(|target| target["webSocketDebuggerUrl"].as_str())
        .unwrap_or_else(|| panic!("no harness page websocket for {url}"))
        .to_owned()
}

fn bring_harness_page_to_front(port: u16, url: &str) {
    let ws_url = cdp_page_websocket_for_url(port, url);
    harness_cdp_call_at_url(&ws_url, "Page.bringToFront", serde_json::json!({}));
}

fn harness_page_visibility(port: u16, url: &str) -> String {
    let ws_url = cdp_page_websocket_for_url(port, url);
    harness_cdp_call_at_url(
        &ws_url,
        "Runtime.evaluate",
        serde_json::json!({
            "expression": "document.visibilityState",
            "returnByValue": true,
        }),
    )["result"]["value"]
        .as_str()
        .unwrap_or_else(|| panic!("no document.visibilityState for {url}"))
        .to_owned()
}

/// Each page's `document.visibilityState`, read twice 100 ms apart until both
/// reads agree, so a window that is still being covered is not sampled.
fn settled_page_visibility(port: u16, urls: &[&str]) -> Vec<String> {
    let read = || {
        urls.iter()
            .map(|url| harness_page_visibility(port, url))
            .collect::<Vec<_>>()
    };
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut last = read();
    loop {
        thread::sleep(Duration::from_millis(100));
        let next = read();
        if next == last {
            return next;
        }
        assert!(
            Instant::now() < deadline,
            "page visibility did not settle: {last:?} then {next:?}"
        );
        last = next;
    }
}

/// The URL of the one page that says it is visible, if exactly one does. The
/// driver tells covered pages from shown ones only by that answer, and takes
/// anything but `visible` as not visible.
fn sole_visible_url<'a>(urls: &[&'a str], states: &[String]) -> Option<&'a str> {
    let mut visible = urls
        .iter()
        .zip(states)
        .filter(|(_, state)| state.as_str() == "visible")
        .map(|(url, _)| *url);
    let only = visible.next()?;
    visible.next().is_none().then_some(only)
}

fn driver_profile_root() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        PathBuf::from(std::env::var_os("LOCALAPPDATA").expect("LOCALAPPDATA"))
            .join("CuaDriver")
            .join("BrowserProfiles")
    }
    #[cfg(target_os = "macos")]
    {
        PathBuf::from(std::env::var_os("HOME").expect("HOME"))
            .join("Library")
            .join("Application Support")
            .join("CuaDriver")
            .join("BrowserProfiles")
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let state = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(std::env::var_os("HOME").expect("HOME"))
                    .join(".local")
                    .join("state")
            });
        state.join("cua-driver").join("browser-profiles")
    }
}

fn profile_entries(root: &Path) -> HashSet<std::ffi::OsString> {
    std::fs::read_dir(root)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name())
        .collect()
}

// Standalone browser E2E observes host-owned browser profiles
// that must stay visible to sandboxed browser packages, so these
// daemons deliberately share the runner's per-user state.
fn spawn_driver(label: &str) -> McpDriver {
    #[cfg(target_os = "macos")]
    let driver = McpDriver::spawn_macos_daemon_proxy_named(label);
    #[cfg(target_os = "linux")]
    let driver = if std::env::var("CUA_E2E_WAYLAND_SESSION").as_deref() == Ok("generic") {
        // Keep Sway IPC available to the out-of-band test oracle while the
        // product under test sees only standard/generic Wayland capabilities.
        McpDriver::spawn_named_with_env(
            label,
            &[
                ("SWAYSOCK", "/dev/null/cua-e2e-withheld"),
                cua_driver_testkit::SHARE_HOST_STATE,
                ("CUA_DRIVER_PERMISSION_MODE", "unrestricted"),
                ("CUA_DRIVER_DANGEROUSLY_BYPASS_APPROVALS", "1"),
            ],
        )
    } else {
        McpDriver::spawn_named_with_env(
            label,
            &[
                cua_driver_testkit::SHARE_HOST_STATE,
                ("CUA_DRIVER_PERMISSION_MODE", "unrestricted"),
                ("CUA_DRIVER_DANGEROUSLY_BYPASS_APPROVALS", "1"),
            ],
        )
    };
    #[cfg(all(not(target_os = "macos"), not(target_os = "linux")))]
    let driver = McpDriver::spawn_named_with_env(
        label,
        &[
            cua_driver_testkit::SHARE_HOST_STATE,
            ("CUA_DRIVER_PERMISSION_MODE", "unrestricted"),
            ("CUA_DRIVER_DANGEROUSLY_BYPASS_APPROVALS", "1"),
        ],
    );
    driver.expect("cua-driver binary/daemon is required for standalone browser E2E")
}

#[cfg(not(target_os = "macos"))]
fn spawn_standard_driver(label: &str) -> McpDriver {
    McpDriver::spawn_named_with_env(
        label,
        &[
            cua_driver_testkit::SHARE_HOST_STATE,
            ("CUA_DRIVER_PERMISSION_MODE", "standard"),
            ("CUA_DRIVER_DANGEROUSLY_BYPASS_APPROVALS", "0"),
        ],
    )
    .expect("cua-driver binary/daemon is required for standalone browser E2E")
}

#[cfg(target_os = "linux")]
fn configure_linux_browser_command(command: &mut Command) {
    command.arg("--password-store=basic");
    let native_wayland = std::env::var("XDG_SESSION_TYPE")
        .is_ok_and(|session| session.eq_ignore_ascii_case("wayland"))
        && std::env::var_os("WAYLAND_DISPLAY").is_some();
    if native_wayland {
        command.arg("--ozone-platform=wayland");
    }
}

fn configure_test_browser_sandbox(command: &mut Command) {
    if std::env::var("CUA_E2E_BROWSER_NO_SANDBOX").as_deref() == Ok("1") {
        command.arg("--no-sandbox");
    }
}

#[cfg(target_os = "windows")]
const TEST_BROWSER_WINDOW_SIZE: &str = "900,640";
#[cfg(target_os = "windows")]
const TEST_BROWSER_HIGH_DPI_WINDOW_SIZE: &str = "440,300";
#[cfg(target_os = "linux")]
const TEST_BROWSER_WINDOW_SIZE: &str = "980,760";
#[cfg(target_os = "linux")]
const TEST_BROWSER_HIGH_DPI_WINDOW_SIZE: &str = "420,280";
#[cfg(target_os = "macos")]
const TEST_BROWSER_WINDOW_SIZE: &str = "980,760";

#[cfg(target_os = "windows")]
const TEST_BROWSER_INITIAL_POSITION: (i32, i32) = (40, 40);
#[cfg(not(target_os = "windows"))]
const TEST_BROWSER_INITIAL_POSITION: (i32, i32) = (80, 80);

fn command_for_browser(
    spec: &BrowserSpec,
    profile: &Path,
    cdp_port: u16,
    url: &str,
    position: (i32, i32),
    _force_high_device_scale: bool,
) -> Command {
    let mut command = Command::new(&spec.executable);
    let output = browser_stderr();
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    let window_size = if _force_high_device_scale {
        // Chromium applies the forced scale to the native window as well as
        // the page and enforces a scaled minimum outer size. Keep the resulting
        // physical bounds inside the interactive runner so the full-desktop
        // sentinel can occlude every sampled point during the strict
        // background-action proof.
        TEST_BROWSER_HIGH_DPI_WINDOW_SIZE
    } else {
        TEST_BROWSER_WINDOW_SIZE
    };
    #[cfg(target_os = "windows")]
    let window_position = if _force_high_device_scale {
        // A scaled inset origin plus Chromium's minimum high-DPI outer width
        // can extend past a small runner even when --window-size is smaller.
        // Anchor this test-owned window at the display origin instead.
        (0, 0)
    } else {
        position
    };
    #[cfg(target_os = "linux")]
    // GNOME may horizontally maximize Chromium after applying server-side
    // frame extents. Anchor this disposable fixture at the display origin so
    // the full-screen sentinel covers the complete compositor-declared frame.
    let window_position = {
        let _ = position;
        (0, 0)
    };
    #[cfg(target_os = "macos")]
    let window_position = position;
    #[cfg(target_os = "macos")]
    let window_size = TEST_BROWSER_WINDOW_SIZE;
    command
        .arg(format!("--remote-debugging-port={cdp_port}"))
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-background-networking")
        .arg("--disable-component-update")
        .arg("--disable-extensions")
        .arg("--disable-default-apps")
        .arg("--site-per-process")
        .arg("--new-window")
        .arg(format!(
            "--window-position={},{}",
            window_position.0, window_position.1
        ))
        .arg(format!("--window-size={window_size}"));
    configure_test_browser_sandbox(&mut command);
    #[cfg(target_os = "macos")]
    configure_macos_test_browser_command(&mut command);
    #[cfg(target_os = "linux")]
    configure_linux_browser_command(&mut command);
    command.arg(url).stdout(Stdio::null()).stderr(output);
    command
}

fn command_for_unprepared_browser(
    spec: &BrowserSpec,
    profile: &Path,
    url: &str,
    position: (i32, i32),
) -> Command {
    let mut command = Command::new(&spec.executable);
    command
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-background-networking")
        .arg("--disable-component-update")
        .arg("--disable-extensions")
        .arg("--disable-default-apps")
        .arg("--new-window")
        .arg(format!("--window-position={},{}", position.0, position.1))
        .arg(format!("--window-size={TEST_BROWSER_WINDOW_SIZE}"));
    configure_test_browser_sandbox(&mut command);
    #[cfg(target_os = "macos")]
    configure_macos_test_browser_command(&mut command);
    #[cfg(target_os = "linux")]
    configure_linux_browser_command(&mut command);
    command
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(browser_stderr());
    command
}

#[cfg(target_os = "macos")]
fn configure_macos_test_browser_command(command: &mut Command) {
    // MediaRouter shows an unrelated local-network system prompt that would
    // cover the browser under test.
    command.arg("--disable-features=MediaRouter");
    // Throwaway test profiles must not read the login keychain: each launch
    // of a binary missing from the "Safe Storage" item's access list shows a
    // Keychain prompt, as Cua Driver's own isolated launches avoid.
    command.arg("--use-mock-keychain");
}

fn browser_stderr() -> Stdio {
    if std::env::var_os("CUA_E2E_BROWSER_STDERR").is_some() {
        Stdio::inherit()
    } else {
        Stdio::null()
    }
}

fn window_ids(driver: &mut McpDriver) -> HashSet<u64> {
    driver
        .call("list_windows", serde_json::json!({}))
        .structured()["windows"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|window| window["window_id"].as_u64())
        .collect()
}

fn wait_for_fixture_window(
    driver: &mut McpDriver,
    before: &HashSet<u64>,
    server: &BrowserFixtureServer,
) -> Option<(u32, u64)> {
    // Fixture navigation is complete before this wait starts. Waiting is
    // topology-neutral; relaunching is not, since the first process may
    // eventually map and leave an extra CDP page.
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        let windows = driver.call("list_windows", serde_json::json!({}));
        if let Some(window) = windows.structured()["windows"]
            .as_array()
            .and_then(|windows| {
                windows.iter().find(|window| {
                    window["window_id"]
                        .as_u64()
                        .is_some_and(|id| !before.contains(&id))
                        && window["title"]
                            .as_str()
                            .is_some_and(|title| title.contains("cua-driver Web Harness"))
                })
            })
        {
            if server.contains("WEB_HARNESS_MARKER_v1") {
                return Some((
                    window["pid"].as_u64().expect("browser window pid") as u32,
                    window["window_id"].as_u64().expect("browser window id"),
                ));
            }
        }
        if Instant::now() >= deadline {
            eprintln!(
                "standalone browser fixture window timed out; before={before:?}; windows={}; journal={}",
                windows.raw,
                server.snapshot()
            );
            return None;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn browser_app_name_matches(spec: &BrowserSpec, app_name: &str) -> bool {
    let app_name = app_name.to_ascii_lowercase();
    match spec.name.as_str() {
        "chrome" => app_name.contains("chrome"),
        "chromium" => app_name.contains("chromium"),
        "edge" => app_name.contains("edge"),
        "brave" => app_name.contains("brave"),
        "helium" => app_name.contains("helium"),
        _ => false,
    }
}

fn wait_for_new_browser_window(
    driver: &mut McpDriver,
    before: &HashSet<u64>,
    spec: &BrowserSpec,
    launched_pid: u32,
) -> Option<(u32, u64)> {
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        let windows = driver.call("list_windows", serde_json::json!({}));
        if let Some(window) = windows.structured()["windows"]
            .as_array()
            .and_then(|windows| {
                windows.iter().find(|window| {
                    window["window_id"]
                        .as_u64()
                        .is_some_and(|id| !before.contains(&id))
                        && window["is_on_screen"] == true
                        && window["bounds"]["width"].as_f64().unwrap_or_default() > 0.0
                        && window["bounds"]["height"].as_f64().unwrap_or_default() > 0.0
                        && (window["pid"].as_u64() == Some(u64::from(launched_pid))
                            || window["app_name"]
                                .as_str()
                                .is_some_and(|app_name| browser_app_name_matches(spec, app_name)))
                })
            })
        {
            return Some((
                window["pid"].as_u64().expect("browser window pid") as u32,
                window["window_id"].as_u64().expect("browser window id"),
            ));
        }
        if Instant::now() >= deadline {
            eprintln!(
                "unprepared browser window timed out; product={}; launched_pid={launched_pid}; before={before:?}; windows={}",
                spec.name,
                windows.raw
            );
            return None;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn wait_for_exact_browser_binding(
    driver: &mut McpDriver,
    pid: u32,
    session: &str,
) -> Option<(u64, ToolResponse)> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let windows = driver.call("list_windows", serde_json::json!({ "pid": pid }));
        for window_id in windows.structured()["windows"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|window| window["window_id"].as_u64())
        {
            let state = driver.call(
                "get_browser_state",
                serde_json::json!({
                    "pid": pid as i64,
                    "window_id": window_id,
                    "session": session,
                }),
            );
            let has_unique_active_tab = state.structured()["tabs"]
                .as_array()
                .is_some_and(|tabs| tabs.iter().filter(|tab| tab["active"] == true).count() == 1);
            if state.structured()["binding_quality"] == "exact" && has_unique_active_tab {
                return Some((window_id, state));
            }
        }
        if Instant::now() >= deadline {
            eprintln!(
                "no exact browser window binding with one active tab for prepared pid {pid}; last windows={}",
                windows.raw
            );
            return None;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn wait_for_pid_windows_to_close(driver: &mut McpDriver, pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let windows = driver.call("list_windows", serde_json::json!({ "pid": pid }));
        let is_empty = windows.structured()["windows"]
            .as_array()
            .is_none_or(Vec::is_empty);
        if is_empty {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "prepared browser windows remained after end_session: {}",
            windows.raw
        );
        thread::sleep(Duration::from_millis(100));
    }
}

/// Per-row browser launch switches.
struct BrowserLaunchFlags {
    force_high_device_scale: bool,
    disable_quiet_notification_prompts: bool,
    force_renderer_accessibility: bool,
}

fn spawn_browser_command(
    driver: &mut McpDriver,
    spec: &BrowserSpec,
    profile: &Path,
    cdp_port: u16,
    url: &str,
    position: (i32, i32),
    flags: BrowserLaunchFlags,
) {
    let BrowserLaunchFlags {
        force_high_device_scale,
        disable_quiet_notification_prompts,
        force_renderer_accessibility,
    } = flags;
    let mut command = command_for_browser(
        spec,
        profile,
        cdp_port,
        url,
        position,
        force_high_device_scale,
    );
    if cfg!(target_os = "windows") && disable_quiet_notification_prompts {
        // Edge defaults to Chromium's quiet notification UI, which exposes
        // only an address-bar indicator and no permission surface to compare.
        // Keep this certification row on the full browser-owned prompt.
        command.arg("--disable-features=QuietNotificationPrompts");
    }
    if force_high_device_scale {
        command.arg("--force-device-scale-factor=2");
    }
    if force_renderer_accessibility {
        // A fresh window can otherwise hold back its page tree from the
        // native accessibility API for minutes on a loaded runner.
        command.arg("--force-renderer-accessibility");
    }
    let child = spawn_in_job(&mut command).expect("launch standalone browser");
    eprintln!(
        "[standalone-browser] spawned {} pid={} profile={} cdp_port={cdp_port}",
        spec.name,
        child.id(),
        profile.display()
    );
    driver.reaper().push(child);
}

fn launch_browser(spec: &BrowserSpec, label: &str) -> BrowserFixture {
    launch_browser_with_html(spec, label, standalone_fixture_html())
}

fn launch_browser_with_html(spec: &BrowserSpec, label: &str, html: String) -> BrowserFixture {
    launch_browser_with_driver(spec, label, html, spawn_driver(label))
}

fn browser_profile(prefix: &str) -> tempfile::TempDir {
    let mut profile = tempfile::Builder::new();
    // Linux must corroborate Helium's packed command line with a private
    // profile and its live SingletonSocket, even on hosts with umask 0002.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        profile.permissions(std::fs::Permissions::from_mode(0o700));
    }
    profile
        .prefix(prefix)
        .tempdir()
        .expect("create browser profile")
}

fn launch_browser_with_driver(
    spec: &BrowserSpec,
    label: &str,
    html: String,
    mut driver: McpDriver,
) -> BrowserFixture {
    let server = BrowserFixtureServer::start(&html);
    let profile = browser_profile("cua-e2e browser-");
    let cdp_port = allocate_loopback_port();
    let before = window_ids(&mut driver);
    spawn_browser_command(
        &mut driver,
        spec,
        profile.path(),
        cdp_port,
        "about:blank",
        TEST_BROWSER_INITIAL_POSITION,
        BrowserLaunchFlags {
            force_high_device_scale: label.contains("multi-tab"),
            disable_quiet_notification_prompts: label.contains("browser-owned-permission"),
            force_renderer_accessibility: label.contains("background-web-click-noop"),
        },
    );
    navigate_initial_page(cdp_port, &server);
    record_browser_provenance(spec, cdp_port);
    let window = wait_for_fixture_window(&mut driver, &before, &server);
    let (pid, window_id) = window.unwrap_or_else(|| {
        panic!(
            "standalone browser fixture did not become visible after bounded URL handoff; journal={}",
            server.snapshot()
        )
    });
    driver.reaper().track_pid(pid);
    BrowserFixture {
        driver,
        server,
        _profile: profile,
        cdp_port,
        pid,
        window_id,
    }
}

fn launch_unprepared_browser(spec: &BrowserSpec, label: &str) -> BrowserFixture {
    let mut driver = spawn_driver(label);
    let server = BrowserFixtureServer::start(&standalone_fixture_html());
    let profile = browser_profile("cua-e2e-existing-browser-");
    let before = window_ids(&mut driver);
    let mut command = command_for_unprepared_browser(
        spec,
        profile.path(),
        "about:blank",
        TEST_BROWSER_INITIAL_POSITION,
    );
    let child = spawn_in_job(&mut command).expect("launch unprepared standalone browser");
    let launched_pid = child.id();
    eprintln!(
        "[standalone-browser] spawned unprepared {} pid={} profile={}",
        spec.name,
        child.id(),
        profile.path().display()
    );
    driver.reaper().push(child);
    let (pid, window_id) = wait_for_new_browser_window(&mut driver, &before, spec, launched_pid)
        .expect("unprepared browser native window");
    driver.reaper().track_pid(pid);
    BrowserFixture {
        driver,
        server,
        _profile: profile,
        cdp_port: 0,
        pid,
        window_id,
    }
}

fn launch_additional_window(fixture: &mut BrowserFixture) -> (BrowserFixtureServer, u32, u64) {
    let html = standalone_fixture_html();
    let server = BrowserFixtureServer::start(&html);
    let before = window_ids(&mut fixture.driver);
    let first_target = cdp_target_for_url(fixture.cdp_port, fixture.server.page_url());
    let first_window = harness_cdp_call(
        fixture.cdp_port,
        "Browser.getWindowForTarget",
        serde_json::json!({"targetId": first_target}),
    );
    let bounds = &first_window["bounds"];
    let created = harness_cdp_call(
        fixture.cdp_port,
        "Target.createTarget",
        serde_json::json!({
            "url": server.page_url(),
            "newWindow": true,
            "left": bounds["left"],
            "top": bounds["top"],
            "width": bounds["width"],
            "height": bounds["height"],
        }),
    );
    assert!(created["targetId"].is_string(), "{created}");
    let window = wait_for_fixture_window(&mut fixture.driver, &before, &server);
    let (pid, window_id) = window.expect("additional standalone browser window did not appear");
    assert_eq!(pid, fixture.pid, "additional window must share browser pid");
    (server, pid, window_id)
}

fn wait_for_text(server: &BrowserFixtureServer, id: &str, expected: &str) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while server.text(id).as_deref() != Some(expected) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(server.text(id).as_deref(), Some(expected));
}

fn wait_for_value(server: &BrowserFixtureServer, id: &str, expected: &str) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while server.value(id).as_deref() != Some(expected) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(server.value(id).as_deref(), Some(expected));
}

fn wait_for_observed(server: &BrowserFixtureServer, marker: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !server.has_observed(marker) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        server.has_observed(marker),
        "fixture never observed {marker:?}: {}",
        server.snapshot()
    );
}

fn bind(fixture: &mut BrowserFixture, session: &str) -> (String, String) {
    let started = fixture
        .driver
        .call("start_session", serde_json::json!({ "session": session }));
    assert!(!started.is_error(), "start_session failed: {}", started.raw);
    let prepared = fixture.driver.call(
        "browser_prepare",
        serde_json::json!({
            "pid": fixture.pid as i64,
            "window_id": fixture.window_id,
            "session": session,
            "strategy": {"kind": "existing_profile"},
        }),
    );
    assert_eq!(prepared.structured()["status"], "ok", "{}", prepared.raw);
    assert_eq!(
        prepared.structured()["action"],
        "attached_existing_profile",
        "{}",
        prepared.raw
    );
    // A newly mapped Wayland toplevel can briefly appear with a protocol-local
    // id before the compositor publishes its stable pid/geometry identity.
    // Model the real client preamble: re-list windows and bind only the id the
    // driver can prove exactly. Refusals remain strict; fixture setup merely
    // waits for the launched browser to finish registering with the desktop.
    let (window_id, state) =
        wait_for_exact_browser_binding(&mut fixture.driver, fixture.pid, session)
            .expect("standalone browser did not expose an exactly bindable window");
    fixture.window_id = window_id;
    let target = state.structured()["target_id"]
        .as_str()
        .expect("target_id")
        .to_owned();
    let tab = state.structured()["tabs"]
        .as_array()
        .and_then(|tabs| tabs.iter().find(|tab| tab["active"] == true))
        .and_then(|tab| tab["tab_id"].as_str())
        .expect("active tab")
        .to_owned();
    (target, tab)
}

fn cdp(
    driver: &mut McpDriver,
    session: &str,
    target: &str,
    tab: &str,
    method: &str,
    params: serde_json::Value,
) -> serde_json::Value {
    let response = driver.call(
        "browser_cdp",
        serde_json::json!({
            "session":session, "target_id":target, "tab_id":tab, "method":method,"params":params,
        }),
    );
    assert_eq!(
        response.structured()["status"],
        "ok",
        "{method}: {}",
        response.text()
    );
    response.structured()["result"].clone()
}

fn evaluate(
    driver: &mut McpDriver,
    session: &str,
    target: &str,
    tab: &str,
    expression: &str,
) -> serde_json::Value {
    cdp(
        driver,
        session,
        target,
        tab,
        "Runtime.evaluate",
        serde_json::json!({"expression": expression,"returnByValue":true}),
    )["result"]["value"]
        .clone()
}

const INCREMENT: &str = "document.getElementById('btn-increment').click()";

fn case(browser: &str, action: &str) -> CaseSpec {
    let mut oracles = vec![
        OracleKind::FixtureState,
        OracleKind::Focus,
        OracleKind::ZOrder,
        OracleKind::NoLeakedInput,
    ];
    if cua_driver_testkit::e2e::DisplayServer::current()
        != cua_driver_testkit::e2e::DisplayServer::Wayland
    {
        oracles.push(OracleKind::Cursor);
    }
    CaseSpec::delivered(
        format!("{}-{browser}-standalone-{action}", std::env::consts::OS),
        browser,
        "standalone-chromium",
        action,
        Targeting::Page,
        Delivery::Background,
        Scope::Window,
        DriverRoute::Cdp,
        oracles,
    )
}

fn prepare_isolated_case(browser: &str) -> CaseSpec {
    case(browser, "browser_prepare_isolated_launch")
}

/// Independent oracle for the Windows isolated-browser token boundary. The
/// ephemeral test daemon inherits this test process's token, so the test
/// token stands in for the Driver's. An elevated Driver must run the browser
/// with a standard-user token: Administrators not enabled and Medium (or
/// lower) integrity below the Driver's.
#[cfg(target_os = "windows")]
fn assert_windows_isolated_browser_token(browser_pid: u32) {
    let driver = windows_token_oracle::posture(None).expect("read the Driver token");
    let browser =
        windows_token_oracle::posture(Some(browser_pid)).expect("read the isolated browser token");
    eprintln!("[isolated-browser-token] driver={driver:?} browser={browser:?}");
    if std::env::var("CUA_E2E_EXPECT_ELEVATED_DRIVER").as_deref() == Ok("1") {
        assert!(
            driver.privileged(),
            "this job must run the Driver elevated to prove the standard-user browser launch: {driver:?}"
        );
    }
    // `elevated` is only logged: a standard-user token derived from an
    // elevated token inherits Windows' TokenElevation flag, which grants no
    // access; Administrators and integrity decide access.
    assert!(
        !browser.administrators_enabled && browser.integrity_rid <= 0x2000,
        "the isolated browser must run with a standard-user token: {browser:?}"
    );
    if driver.privileged() {
        assert!(
            browser.integrity_rid < driver.integrity_rid,
            "the isolated browser must run below the elevated Driver's integrity: driver={driver:?} browser={browser:?}"
        );
    }
}

#[cfg(target_os = "windows")]
mod windows_token_oracle {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{
        CreateWellKnownSid, EqualSid, GetSidSubAuthority, GetSidSubAuthorityCount,
        GetTokenInformation, TokenElevation, TokenGroups, TokenIntegrityLevel,
        WinBuiltinAdministratorsSid, PSID, SID_AND_ATTRIBUTES, TOKEN_ELEVATION, TOKEN_GROUPS,
        TOKEN_INFORMATION_CLASS, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    const SE_GROUP_ENABLED: u32 = 0x4;
    const SE_GROUP_USE_FOR_DENY_ONLY: u32 = 0x10;

    #[derive(Debug)]
    pub(super) struct Posture {
        pub elevated: bool,
        pub administrators_enabled: bool,
        pub integrity_rid: u32,
    }

    impl Posture {
        pub fn privileged(&self) -> bool {
            self.elevated || self.administrators_enabled || self.integrity_rid >= 0x3000
        }
    }

    struct Handle(HANDLE);
    impl Drop for Handle {
        fn drop(&mut self) {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    fn information(token: HANDLE, class: TOKEN_INFORMATION_CLASS) -> Result<Vec<u64>, String> {
        let mut needed = 0u32;
        let _ = unsafe { GetTokenInformation(token, class, None, 0, &mut needed) };
        let mut buffer = vec![0u64; (needed as usize).div_ceil(8).max(1)];
        unsafe {
            GetTokenInformation(
                token,
                class,
                Some(buffer.as_mut_ptr().cast()),
                needed,
                &mut needed,
            )
        }
        .map_err(|error| format!("GetTokenInformation({}): {error}", class.0))?;
        Ok(buffer)
    }

    /// Token posture of `pid`, or of this process for `None`.
    pub(super) fn posture(pid: Option<u32>) -> Result<Posture, String> {
        let process = match pid {
            Some(pid) => Some(Handle(
                unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
                    .map_err(|error| format!("OpenProcess({pid}): {error}"))?,
            )),
            None => None,
        };
        let process_handle = process
            .as_ref()
            .map_or_else(|| unsafe { GetCurrentProcess() }, |handle| handle.0);
        let mut token = HANDLE::default();
        unsafe { OpenProcessToken(process_handle, TOKEN_QUERY, &mut token) }
            .map_err(|error| format!("OpenProcessToken: {error}"))?;
        let token = Handle(token);

        let elevation = information(token.0, TokenElevation)?;
        let elevated =
            unsafe { (*elevation.as_ptr().cast::<TOKEN_ELEVATION>()).TokenIsElevated } != 0;

        let label = information(token.0, TokenIntegrityLevel)?;
        let sid = unsafe { (*label.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid };
        let integrity_rid = unsafe {
            let count = *GetSidSubAuthorityCount(sid);
            *GetSidSubAuthority(sid, u32::from(count) - 1)
        };

        let mut sid_buffer = [0u64; 12];
        let mut sid_size = std::mem::size_of_val(&sid_buffer) as u32;
        let administrators = PSID(sid_buffer.as_mut_ptr().cast());
        unsafe {
            CreateWellKnownSid(
                WinBuiltinAdministratorsSid,
                None,
                Some(administrators),
                &mut sid_size,
            )
        }
        .map_err(|error| format!("CreateWellKnownSid: {error}"))?;
        let groups = information(token.0, TokenGroups)?;
        let header = groups.as_ptr().cast::<TOKEN_GROUPS>();
        let count = unsafe { (*header).GroupCount } as usize;
        let first = unsafe { std::ptr::addr_of!((*header).Groups).cast::<SID_AND_ATTRIBUTES>() };
        let administrators_enabled = (0..count).any(|index| {
            let group = unsafe { *first.add(index) };
            unsafe { EqualSid(group.Sid, administrators) }.is_ok()
                && group.Attributes & SE_GROUP_USE_FOR_DENY_ONLY == 0
                && group.Attributes & SE_GROUP_ENABLED != 0
        });
        Ok(Posture {
            elevated,
            administrators_enabled,
            integrity_rid,
        })
    }
}

fn refusal_case(browser: &str, action: &str, code: RefusalCode) -> CaseSpec {
    case(browser, action).expecting_refusal(vec![code])
}

fn foreground_page_case(browser: &str, action: &str) -> CaseSpec {
    CaseSpec::delivered(
        format!("{}-{browser}-standalone-{action}", std::env::consts::OS),
        browser,
        "standalone-chromium",
        action,
        Targeting::Page,
        Delivery::Foreground,
        Scope::Window,
        DriverRoute::Cdp,
        vec![OracleKind::FixtureState],
    )
}

#[cfg(target_os = "macos")]
fn generic_type_text_case(browser: &str) -> CaseSpec {
    CaseSpec::delivered(
        format!(
            "{}-{browser}-standalone-generic-type-text-completion",
            std::env::consts::OS
        ),
        browser,
        "standalone-chromium",
        "generic_type_text_completion",
        Targeting::Px,
        Delivery::Background,
        Scope::Window,
        DriverRoute::MacosCgEventPid,
        vec![
            OracleKind::FixtureState,
            OracleKind::Focus,
            OracleKind::ZOrder,
            OracleKind::NoLeakedInput,
            OracleKind::Cursor,
        ],
    )
}

#[cfg(target_os = "macos")]
fn web_type_text_verification_case(browser: &str) -> CaseSpec {
    CaseSpec::delivered(
        format!(
            "{}-{browser}-standalone-web-type-text-verification",
            std::env::consts::OS
        ),
        browser,
        "standalone-chromium",
        "web_type_text_verification",
        Targeting::Px,
        Delivery::Foreground,
        Scope::Window,
        DriverRoute::MacosCgEventHid,
        vec![OracleKind::FixtureState, OracleKind::Protocol],
    )
}

fn run_with_background_oracles(
    fixture: &mut BrowserFixture,
    action: impl FnOnce(&mut BrowserFixture) -> Observation,
) -> Observation {
    let sentinel = ForegroundSentinel::launch(&mut fixture.driver);
    let target = TargetWindow {
        pid: fixture.pid,
        native_id: fixture.window_id,
    };

    // Chromium can occasionally map a fresh Windows profile as iconic even
    // when no minimized launch flag was requested. Normalize the test-owned
    // window before the recording boundary, then put the sentinel back in
    // front. Dispatch still requires the target to be visibly mapped and
    // fully occluded; this does not retry or weaken the action assertion.
    let raised = fixture.driver.call(
        "bring_to_front",
        serde_json::json!({
            "pid": target.pid,
            "window_id": target.native_id,
        }),
    );
    assert!(
        !raised.is_error(),
        "normalize standalone browser window posture: {}",
        raised.raw
    );
    sentinel
        .prepare_background_observation(&mut fixture.driver, target)
        .expect("establish standalone browser background posture");
    fixture.driver.start_behavior_recording();
    sentinel
        .prepare_background_observation(&mut fixture.driver, target)
        .expect("restore standalone browser background posture");
    let (mut observation, passed) = sentinel
        .observe_background(target, || action(fixture))
        .expect("observe standalone browser desktop effects");
    observation.passed_oracles.extend(passed);
    observation
}

fn run_browser_state(spec: &BrowserSpec) {
    execute_case(case(&spec.name, "browser_state_snapshot"), |evidence| {
        let html = standalone_fixture_html().replace(
            "</body>",
            r#"<p><span title="18 November 2026, 09:20 UTC">1 month ago</span></p></body>"#,
        );
        let mut fixture = launch_browser_with_html(
            spec,
            &format!("{}-{}-browser-state", std::env::consts::OS, spec.name),
            html,
        );
        *evidence = recording_evidence(fixture.driver.recording_dir());
        let session = format!("browser-state-{}", fixture.pid);
        run_with_background_oracles(&mut fixture, |fixture| {
            let (target, tab) = bind(fixture, &session);
            wait_for_text(&fixture.server, "lbl-counter", "counter=0");
            let response = fixture.driver.call(
                "get_browser_state",
                serde_json::json!({
                    "session":session,"pid":fixture.pid,"window_id":fixture.window_id,
                    "refresh_target_id":target,"tab_id":tab,
                    "include_snapshot":true,"include_screenshot":true
                }),
            );
            assert!(!response.is_error(), "{}", response.text());
            let state = response.structured();
            assert_eq!(state["tab_id"], tab);
            let tree = state["snapshot"].as_str().expect("indexed Chrome tree");
            assert!(tree.contains("counter=0"), "{tree}");
            assert!(
                tree.contains("description=\"18 November 2026, 09:20 UTC\"")
                    && tree.contains("StaticText \"1 month ago\""),
                "{tree}"
            );
            assert!(
                tree.lines()
                    .any(|line| line.contains("] button \"Increment\"")
                        && line.contains("bounds=")
                        && line.contains("#btn-increment")),
                "{tree}"
            );
            for query in ["1 month ago", "18 November 2026"] {
                let filtered = fixture.driver.call(
                    "get_browser_state",
                    serde_json::json!({
                        "session":session,"pid":fixture.pid,"window_id":fixture.window_id,
                        "refresh_target_id":target,"tab_id":tab,
                        "query":query
                    }),
                );
                assert!(!filtered.is_error(), "query={query}: {}", filtered.text());
                let filtered_tree = filtered.structured()["snapshot"]
                    .as_str()
                    .expect("filtered Chrome tree");
                assert!(
                    filtered_tree.contains("description=\"18 November 2026, 09:20 UTC\"")
                        && filtered_tree.contains("StaticText \"1 month ago\""),
                    "query={query}: {filtered_tree}"
                );
            }
            assert!(state["capture_id"].as_str().is_some_and(|s| !s.is_empty()));
            let encoded = response.raw["result"]["content"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["mimeType"] == "image/png")
                .expect("CDP image")["data"]
                .as_str()
                .unwrap();
            let png = base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .unwrap();
            let image = image::load_from_memory(&png).expect("valid page PNG");
            assert_eq!(
                state["coordinate_space"],
                serde_json::json!({"width":image.width(),"height":image.height()})
            );
            Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
        })
    });
}

fn run_roundtrip(spec: &BrowserSpec) {
    let scenario = format!(
        "{}-{}-standalone-roundtrip",
        std::env::consts::OS,
        spec.name
    );
    execute_case(case(&spec.name, "browser_tool_roundtrip"), |evidence| {
        let mut fixture = launch_browser(spec, &scenario);
        *evidence = recording_evidence(fixture.driver.recording_dir());
        let session = format!("standalone-roundtrip-{}", fixture.pid);
        run_with_background_oracles(&mut fixture, |fixture| {
            let (target, tab) = bind(fixture, &session);
            evaluate(&mut fixture.driver, &session, &target, &tab, INCREMENT);
            wait_for_text(&fixture.server, "lbl-counter", "counter=1");
            evaluate(&mut fixture.driver, &session, &target, &tab,
                "const field = document.getElementById('txt-input'); field.value = 'standalone-browser'; field.dispatchEvent(new Event('input', {bubbles:true}))");
            wait_for_value(&fixture.server, "txt-input", "standalone-browser");

            Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
        })
    });
}

#[cfg(target_os = "macos")]
fn native_omnibox(snapshot: &ToolResponse) -> (u64, f64, f64, String) {
    let index = element_index_containing(snapshot.tree_text(), "Address and search bar")
        .unwrap_or_else(|| panic!("native browser omnibox missing: {}", snapshot.tree_text()));
    let elements = snapshot.structured()["elements"]
        .as_array()
        .expect("native window snapshot elements");
    let element = elements
        .iter()
        .find(|element| element["element_index"].as_u64() == Some(index))
        .unwrap_or_else(|| panic!("omnibox element [{index}] missing: {}", snapshot.raw));
    let frame = element["frame"]
        .as_object()
        .unwrap_or_else(|| panic!("omnibox [{index}] has no frame: {}", snapshot.raw));
    let window = elements
        .iter()
        .find(|element| element["role"] == "AXWindow")
        .and_then(|element| element["frame"].as_object())
        .unwrap_or_else(|| panic!("native browser window frame missing: {}", snapshot.raw));
    let window_width = window["w"].as_f64().expect("browser window width");
    let scale = snapshot.structured()["screenshot_width"]
        .as_f64()
        .expect("browser screenshot width")
        / window_width;
    let x = (frame["x"].as_f64().expect("omnibox x") - window["x"].as_f64().expect("window x")
        + frame["w"].as_f64().expect("omnibox width") / 2.0)
        * scale;
    let y = (frame["y"].as_f64().expect("omnibox y") - window["y"].as_f64().expect("window y")
        + frame["h"].as_f64().expect("omnibox height") / 2.0)
        * scale;
    (
        index,
        x,
        y,
        element["value"].as_str().unwrap_or_default().to_owned(),
    )
}

#[cfg(target_os = "macos")]
fn wait_for_native_omnibox_value(fixture: &mut BrowserFixture, expected: &str) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let snapshot = fixture.driver.call(
            "get_window_state",
            serde_json::json!({
                "pid": fixture.pid as i64,
                "window_id": fixture.window_id,

            }),
        );
        let (_, _, _, value) = native_omnibox(&snapshot);
        if value == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "native omnibox value did not reach {expected:?}; actual={value:?}"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(target_os = "macos")]
fn run_native_omnibox_select_all(spec: &BrowserSpec) {
    let scenario = format!("macos-{}-native-omnibox-select-all", spec.name);
    let case = CaseSpec::delivered(
        scenario.clone(),
        spec.name.clone(),
        "standalone-chromium-native-chrome",
        "hotkey_cmd_a_replace",
        Targeting::Px,
        Delivery::Foreground,
        Scope::Window,
        DriverRoute::MacosCgEventHid,
        vec![OracleKind::FixtureState],
    );
    execute_case(case, |evidence| {
        let mut fixture = launch_browser(spec, &scenario);
        *evidence = recording_evidence(fixture.driver.recording_dir());
        let snapshot = fixture.driver.call(
            "get_window_state",
            serde_json::json!({
                "pid": fixture.pid as i64,
                "window_id": fixture.window_id,

            }),
        );
        let (index, x, y, _) = native_omnibox(&snapshot);
        let initial = "cua-hotkey-initial";
        let replacement = "cua-hotkey-replacement";
        let seeded = fixture.driver.call(
            "set_value",
            serde_json::json!({
                "pid": fixture.pid as i64,
                "window_id": fixture.window_id,
                "element_token": snapshot.element_token(index),
                "value": initial,
            }),
        );
        assert!(!seeded.is_error(), "seed native omnibox: {}", seeded.raw);
        wait_for_native_omnibox_value(&mut fixture, initial);
        // Seeding is fixture setup; the behavior under test starts at Cmd+A.
        fixture.driver.start_behavior_recording();

        let selected = fixture.driver.call(
            "press_key",
            serde_json::json!({
                "pid": fixture.pid as i64,
                "window_id": fixture.window_id,
                "x": x,
                "y": y,
                "key": "a", "modifiers": ["cmd"],
                "delivery_mode": "foreground",
            }),
        );
        assert!(
            !selected.is_error(),
            "native omnibox Cmd+A: {}",
            selected.raw
        );
        assert_eq!(
            selected.action_effect(),
            Some("unverifiable"),
            "{}",
            selected.raw
        );
        assert_eq!(
            selected.action_route(),
            Some("global_input"),
            "{}",
            selected.raw
        );

        let replaced = fixture.driver.call(
            "type_text",
            serde_json::json!({
                "pid": fixture.pid as i64,
                "window_id": fixture.window_id,
                "x": x,
                "y": y,
                "text": replacement,
                "delivery_mode": "foreground",
            }),
        );
        assert!(
            !replaced.is_error(),
            "replace native omnibox: {}",
            replaced.raw
        );
        wait_for_native_omnibox_value(&mut fixture, replacement);
        Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
    });
}

#[cfg(target_os = "macos")]
const WEB_CONTENT_POLL_TIMEOUT: Duration = Duration::from_secs(60);
#[cfg(target_os = "macos")]
const WEB_CONTENT_POLL_INTERVAL: Duration = Duration::from_millis(250);

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GenericEditorLookup {
    Found(u64),
    Pending,
    Missing,
}

#[cfg(target_os = "macos")]
#[derive(Debug, PartialEq, Eq)]
enum GenericEditorWaitError<S> {
    Missing(S),
    TimedOutWhilePending(S),
}

#[cfg(target_os = "macos")]
fn classify_generic_editor_snapshot(
    tree_text: &str,
    structured: &serde_json::Value,
) -> GenericEditorLookup {
    if let Some(index) = element_index_containing(tree_text, "generic-long-editor") {
        GenericEditorLookup::Found(index)
    } else if structured
        .get("web_content_pending")
        .is_some_and(|value| !value.is_null())
    {
        GenericEditorLookup::Pending
    } else {
        GenericEditorLookup::Missing
    }
}

#[cfg(target_os = "macos")]
fn wait_for_generic_editor_in_tree<S>(
    deadline: Instant,
    interval: Duration,
    mut now: impl FnMut() -> Instant,
    mut sleep: impl FnMut(Duration),
    mut read: impl FnMut() -> S,
    mut classify: impl FnMut(&S) -> GenericEditorLookup,
) -> Result<u64, GenericEditorWaitError<S>> {
    loop {
        let state = read();
        match classify(&state) {
            GenericEditorLookup::Found(index) => return Ok(index),
            GenericEditorLookup::Pending if now() < deadline => sleep(interval),
            GenericEditorLookup::Pending => {
                return Err(GenericEditorWaitError::TimedOutWhilePending(state));
            }
            GenericEditorLookup::Missing => return Err(GenericEditorWaitError::Missing(state)),
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn generic_editor_poll_retries_only_while_web_content_is_pending() {
    let pending = serde_json::json!({"web_content_pending": "still building page tree"});
    let ready = serde_json::json!({});
    let null_pending = serde_json::json!({"web_content_pending": null});

    assert_eq!(
        classify_generic_editor_snapshot("  - [7] AXTextArea [id=\"generic-long-editor\"]", &ready),
        GenericEditorLookup::Found(7)
    );
    assert_eq!(
        classify_generic_editor_snapshot(
            "  - [7] AXTextArea [id=\"generic-long-editor\"]",
            &pending
        ),
        GenericEditorLookup::Found(7)
    );
    assert_eq!(
        classify_generic_editor_snapshot("  [1] AXToolbar", &pending),
        GenericEditorLookup::Pending
    );
    assert_eq!(
        classify_generic_editor_snapshot("  [1] AXToolbar", &ready),
        GenericEditorLookup::Missing
    );
    assert_eq!(
        classify_generic_editor_snapshot("  [1] AXToolbar", &null_pending),
        GenericEditorLookup::Missing
    );

    let base = Instant::now();
    let clock = std::cell::Cell::new(base);
    let mut sleeps = Vec::new();
    let mut responses = vec![
        ("chrome-only-1", GenericEditorLookup::Pending),
        ("chrome-only-2", GenericEditorLookup::Pending),
        ("with-editor", GenericEditorLookup::Found(42)),
    ]
    .into_iter();
    let found = wait_for_generic_editor_in_tree(
        base + Duration::from_secs(60),
        Duration::from_millis(250),
        || clock.get(),
        |duration| {
            sleeps.push(duration);
            clock.set(clock.get() + duration);
        },
        || responses.next().expect("pending then found response"),
        |(_, lookup)| *lookup,
    );
    assert_eq!(found, Ok(42));
    assert_eq!(
        sleeps,
        vec![Duration::from_millis(250), Duration::from_millis(250)]
    );

    let mut missing_calls = 0;
    let missing = wait_for_generic_editor_in_tree(
        base + Duration::from_secs(60),
        Duration::from_millis(250),
        || base,
        |_| panic!("must not sleep when web_content_pending is absent"),
        || {
            missing_calls += 1;
            "materialized-without-editor"
        },
        |_| GenericEditorLookup::Missing,
    );
    assert_eq!(
        missing,
        Err(GenericEditorWaitError::Missing(
            "materialized-without-editor"
        ))
    );
    assert_eq!(missing_calls, 1);

    let timeout_clock = std::cell::Cell::new(base);
    let mut timeout_calls = 0;
    let timed_out = wait_for_generic_editor_in_tree(
        base + Duration::from_millis(500),
        Duration::from_millis(250),
        || timeout_clock.get(),
        |duration| timeout_clock.set(timeout_clock.get() + duration),
        || {
            timeout_calls += 1;
            timeout_calls
        },
        |_| GenericEditorLookup::Pending,
    );
    assert_eq!(
        timed_out,
        Err(GenericEditorWaitError::TimedOutWhilePending(3))
    );
}

#[cfg(target_os = "macos")]
fn generic_editor_coordinates(fixture: &mut BrowserFixture) -> (f64, f64) {
    // Poll without screenshots while a cold browser still reports
    // `web_content_pending` so a slow page-tree build past the initial wait
    // matches `web_element_token`, while a materialized tree missing the editor
    // fails immediately.
    let deadline = Instant::now() + WEB_CONTENT_POLL_TIMEOUT;
    match wait_for_generic_editor_in_tree(
        deadline,
        WEB_CONTENT_POLL_INTERVAL,
        Instant::now,
        thread::sleep,
        || {
            let state = fixture.driver.call(
                "get_window_state",
                serde_json::json!({
                    "pid": fixture.pid as i64,
                    "window_id": fixture.window_id,
                    "include_screenshot": false,
                }),
            );
            assert!(!state.is_error(), "native browser snapshot: {}", state.raw);
            state
        },
        |state| classify_generic_editor_snapshot(state.tree_text(), state.structured()),
    ) {
        Ok(_) => {}
        Err(GenericEditorWaitError::TimedOutWhilePending(state)) => {
            panic!(
                "generic long editor must be present in the native AX tree (timed out after {}s while web_content_pending remained set): {}",
                WEB_CONTENT_POLL_TIMEOUT.as_secs(),
                state.raw
            );
        }
        Err(GenericEditorWaitError::Missing(state)) => {
            panic!(
                "generic long editor must be present in the native AX tree: {}",
                state.raw
            );
        }
    }
    element_center(fixture, "generic-long-editor")
}

/// The centre of the element with this label, in pixels of a fresh screenshot.
#[cfg(target_os = "macos")]
fn element_center(fixture: &mut BrowserFixture, label: &str) -> (f64, f64) {
    let state = fixture.driver.call(
        "get_window_state",
        serde_json::json!({
            "pid": fixture.pid as i64,
            "window_id": fixture.window_id,
        }),
    );
    assert!(!state.is_error(), "native browser snapshot: {}", state.raw);
    let index = element_index_containing(state.tree_text(), label).unwrap_or_else(|| {
        panic!(
            "{label} must be present in the native AX tree: {}",
            state.tree_text()
        )
    });
    let elements = state.structured()["elements"]
        .as_array()
        .expect("native snapshot elements");
    let editor_frame = elements
        .iter()
        .find(|element| element["element_index"].as_u64() == Some(index))
        .and_then(|element| element["frame"].as_object())
        .expect("element frame");
    let window_frame = elements
        .iter()
        .find(|element| element["role"].as_str() == Some("AXWindow"))
        .and_then(|element| element["frame"].as_object())
        .expect("browser AXWindow frame");
    let window_x = window_frame["x"].as_f64().expect("window x");
    let window_y = window_frame["y"].as_f64().expect("window y");
    let window_width = window_frame["w"].as_f64().expect("window width");
    let scale = state.structured()["screenshot_width"]
        .as_f64()
        .expect("screenshot width")
        / window_width;
    let x = (editor_frame["x"].as_f64().expect("editor x")
        + editor_frame["w"].as_f64().expect("editor width") / 2.0
        - window_x)
        * scale;
    let y = (editor_frame["y"].as_f64().expect("editor y")
        + editor_frame["h"].as_f64().expect("editor height") / 2.0
        - window_y)
        * scale;
    (x, y)
}

#[cfg(target_os = "macos")]
fn run_generic_type_text_completion(spec: &BrowserSpec) {
    let scenario = format!(
        "{}-{}-standalone-generic-type-text-completion",
        std::env::consts::OS,
        spec.name
    );
    execute_case(generic_type_text_case(&spec.name), |evidence| {
        let mut fixture =
            launch_browser_with_html(spec, &scenario, standalone_generic_type_text_html());
        *evidence = recording_evidence(fixture.driver.recording_dir());
        run_with_background_oracles(&mut fixture, |fixture| {
            let (x, y) = generic_editor_coordinates(fixture);

            let payload = format!("BEGIN-{}-END", "0123456789abcdef".repeat(52));
            let requested_chars = payload.chars().count();
            let typed = fixture.driver.call(
                "type_text",
                serde_json::json!({
                    "pid": fixture.pid as i64,
                    "window_id": fixture.window_id,
                    "x": x,
                    "y": y,
                    "text": payload,
                    "delay_ms": 0,
                }),
            );
            assert!(
                !typed.is_error(),
                "generic long type_text failed: {}",
                typed.raw
            );
            assert_eq!(typed.action_effect(), Some("unverifiable"), "{}", typed.raw);
            assert!(
                typed.structured().get("requested_chars").is_none()
                    && typed.structured().get("delivered_chars").is_none(),
                "the narrow action result must not echo request accounting: {}",
                typed.raw
            );

            // Read the DOM synchronously after type_text returns. No fixture
            // polling is allowed here: the tool's completion is the behavior
            // under test, and the distinctive END sentinel proves the queued
            // renderer tail was consumed before it returned.
            let ws_url = cdp_page_websocket_for_url(fixture.cdp_port, fixture.server.page_url());
            let value = harness_cdp_call_at_url(
                &ws_url,
                "Runtime.evaluate",
                serde_json::json!({
                    "expression": "document.getElementById('generic-long-editor').innerText",
                    "returnByValue": true,
                }),
            )["result"]["value"]
                .as_str()
                .expect("generic long editor DOM value")
                .to_owned();
            assert_eq!(value.chars().count(), requested_chars);
            assert!(value.ends_with("-END"), "missing END sentinel: {value:?}");
            assert_eq!(value, payload);

            Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
        })
    });
}

#[cfg(target_os = "macos")]
fn run_web_type_text_verification(spec: &BrowserSpec) {
    let scenario = format!(
        "{}-{}-standalone-web-type-text-verification",
        std::env::consts::OS,
        spec.name
    );
    execute_case(web_type_text_verification_case(&spec.name), |evidence| {
        let mut fixture =
            launch_browser_with_html(spec, &scenario, standalone_generic_type_text_html());
        *evidence = recording_evidence(fixture.driver.recording_dir());
        let (x, y) = generic_editor_coordinates(&mut fixture);
        fixture.driver.start_behavior_recording();
        let payload = "cua-web-verification-honesty";
        let typed = fixture.driver.call(
            "type_text",
            serde_json::json!({
                "pid": fixture.pid as i64,
                "window_id": fixture.window_id,
                "x": x,
                "y": y,
                "text": payload,
                "delivery_mode": "foreground",
            }),
        );
        assert!(!typed.is_error(), "web type_text failed: {}", typed.raw);
        assert_eq!(typed.action_route(), Some("global_input"), "{}", typed.raw);
        assert_eq!(
            typed.action_delivery_mode(),
            Some("foreground"),
            "{}",
            typed.raw
        );
        assert_eq!(typed.action_effect(), Some("unverifiable"), "{}", typed.raw);
        assert_eq!(
            typed.structured()["escalation"]["target"],
            "page",
            "{}",
            typed.raw
        );

        let ws_url = cdp_page_websocket_for_url(fixture.cdp_port, fixture.server.page_url());
        let value = harness_cdp_call_at_url(
            &ws_url,
            "Runtime.evaluate",
            serde_json::json!({
                "expression": "document.getElementById('generic-long-editor').innerText",
                "returnByValue": true,
            }),
        )["result"]["value"]
            .as_str()
            .expect("generic long editor DOM value")
            .to_owned();
        assert_eq!(
            value, payload,
            "fixture DOM is the independent delivery oracle"
        );

        Observation::delivered(
            vec![OracleKind::FixtureState, OracleKind::Protocol],
            Evidence::default(),
        )
    });
}

/// A foreground pixel click on a window that another app covers brings it
/// forward and presses the page once, every time. The press used to go out
/// while the browser still was inactive or behind, so the page only showed the
/// hover, in more than half of the clicks. One round would often miss that.
#[cfg(target_os = "macos")]
fn run_foreground_covered_pixel_click(spec: &BrowserSpec) {
    const ROUNDS: usize = 10;
    let scenario = format!("macos-{}-standalone-foreground-covered-click", spec.name);
    let case = CaseSpec::delivered(
        scenario.clone(),
        spec.name.clone(),
        "standalone-chromium",
        "foreground_covered_pixel_click",
        Targeting::Px,
        Delivery::Foreground,
        Scope::Window,
        DriverRoute::MacosCgEventHid,
        vec![OracleKind::FixtureState],
    );
    execute_case(case, |evidence| {
        let mut fixture = launch_browser_with_html(spec, &scenario, standalone_canvas_html());
        *evidence = recording_evidence(fixture.driver.recording_dir());
        wait_for_text(&fixture.server, "canvas-point", "canvas=idle");
        let sentinel = ForegroundSentinel::launch(&mut fixture.driver);
        let target = TargetWindow {
            pid: fixture.pid,
            native_id: fixture.window_id,
        };
        let session = format!("standalone-foreground-covered-click-{}", fixture.pid);
        fixture.driver.start_behavior_recording();
        for round in 1..=ROUNDS {
            sentinel
                .prepare_background_observation(&mut fixture.driver, target)
                .expect("cover the browser window");
            let state = fixture.driver.call(
                "get_window_state",
                serde_json::json!({
                    "pid": fixture.pid as i64,
                    "window_id": fixture.window_id,
                    "session": session,
                }),
            );
            assert!(!state.is_error(), "window capture: {}", state.raw);
            let shot = state.structured();
            let at = |key: &str, fraction: f64| {
                let size = shot[key]
                    .as_f64()
                    .unwrap_or_else(|| panic!("window capture has no {key}: {}", state.raw));
                (size * fraction).round()
            };
            let click = fixture.driver.call(
                "click",
                serde_json::json!({
                    "session": session,
                    "pid": fixture.pid as i64,
                    "window_id": fixture.window_id,
                    "x": at("screenshot_width", 0.5),
                    "y": at("screenshot_height", 0.75),
                    "capture_id": shot["capture_id"].as_str().expect("capture_id"),
                    "delivery_mode": "foreground",
                }),
            );
            assert!(!click.is_error(), "click {round}: {}", click.raw);
            assert_eq!(click.action_route(), Some("global_input"), "{}", click.raw);
            // The canvas counts every press, so a lost or repeated one in any
            // round leaves the count wrong.
            let expected = format!("canvas={round}:");
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                let seen = fixture.server.text("canvas-point").unwrap_or_default();
                if seen.starts_with(&expected) {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "click {round} of {ROUNDS} was reported as sent, but the page saw {seen}: {}",
                    click.raw
                );
                thread::sleep(Duration::from_millis(50));
            }
        }
        Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
    });
}

/// The element token of the page control labelled `label`, read again for a
/// bounded time while Chrome finishes building the page tree.
#[cfg(target_os = "macos")]
fn web_element_token(fixture: &mut BrowserFixture, label: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let state = fixture.driver.call(
            "get_window_state",
            serde_json::json!({
                "pid": fixture.pid as i64,
                "window_id": fixture.window_id,
                "include_screenshot": false,
            }),
        );
        assert!(!state.is_error(), "native browser snapshot: {}", state.raw);
        if let Some(index) = element_index_containing(state.tree_text(), label) {
            return state.element_token(index).to_owned();
        }
        assert!(
            Instant::now() < deadline,
            "{label} missing from the AX tree: {}",
            state.raw
        );
        thread::sleep(Duration::from_millis(250));
    }
}

/// #4243: a background element click on web content that leaves the page
/// unchanged reports `suspected_noop` with a foreground escalation, not a bare
/// `unverifiable`; a press the page handles stays `unverifiable` and lands.
#[cfg(target_os = "macos")]
fn run_background_web_click_noop(spec: &BrowserSpec) {
    let scenario = format!("macos-{}-standalone-background-web-click-noop", spec.name);
    let case = CaseSpec::delivered(
        scenario.clone(),
        spec.name.clone(),
        "standalone-chromium",
        "background_web_click_noop",
        Targeting::Ax,
        Delivery::Background,
        Scope::Window,
        DriverRoute::MacosAxAction,
        vec![
            OracleKind::FixtureState,
            OracleKind::Focus,
            OracleKind::ZOrder,
            OracleKind::NoLeakedInput,
        ],
    );
    execute_case(case, |evidence| {
        let mut fixture =
            launch_browser_with_html(spec, &scenario, standalone_focus_gated_click_html());
        *evidence = recording_evidence(fixture.driver.recording_dir());
        wait_for_text(&fixture.server, "lbl-counter", "counter=0");
        // Chrome builds the page's accessibility tree on the first reads.
        web_element_token(&mut fixture, "Activate focus-gated control");
        run_with_background_oracles(&mut fixture, |fixture| {
            let click = |fixture: &mut BrowserFixture, label: &str| {
                let token = web_element_token(fixture, label);
                // The pid lets the recording mark where a suspected no-op was
                // aimed; its evidence check requires that marker.
                fixture.driver.call(
                    "click",
                    serde_json::json!({
                        "pid": fixture.pid as i64,
                        "element_token": token,
                        "delivery_mode": "background",
                    }),
                )
            };

            let gated = click(fixture, "Activate focus-gated control");
            assert!(!gated.is_error(), "focus-gated click: {}", gated.raw);
            assert_eq!(
                gated.action_effect(),
                Some("suspected_noop"),
                "{}",
                gated.raw
            );
            assert_eq!(gated.action_route(), Some("accessibility"), "{}", gated.raw);
            assert_eq!(
                gated.structured()["escalation"]["target"],
                "foreground",
                "{}",
                gated.raw
            );
            assert_eq!(
                gated.structured()["escalation"]["reason"],
                "suspected_noop",
                "{}",
                gated.raw
            );
            assert_eq!(
                fixture
                    .server
                    .text("standalone-focus-gated-state")
                    .as_deref(),
                Some("activation=idle"),
                "the background press must not have activated the gated control"
            );

            let plain = click(fixture, "Increment");
            assert!(!plain.is_error(), "plain click: {}", plain.raw);
            assert_eq!(plain.action_effect(), Some("unverifiable"), "{}", plain.raw);
            assert!(
                plain.structured().get("escalation").is_none(),
                "a press the page handled must not escalate: {}",
                plain.raw
            );
            wait_for_text(&fixture.server, "lbl-counter", "counter=1");

            Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
        })
    });
}

/// Typing after a click never reaches the address bar that had the keyboard before. After a click
/// on a page field, by element or at its x,y, the text goes to the field. After one on a button of
/// the page, which takes no focus, it is refused. A click on the address bar still types there.
#[cfg(target_os = "macos")]
fn run_click_moves_typing_off_address_bar(spec: &BrowserSpec) {
    let scenario = format!("macos-{}-click-moves-typing-off-address-bar", spec.name);
    let case = CaseSpec::delivered(
        scenario.clone(),
        spec.name.clone(),
        "standalone-chromium-native-chrome",
        "click_moves_typing_off_address_bar",
        Targeting::Ax,
        Delivery::Background,
        Scope::Window,
        DriverRoute::MacosAxAction,
        vec![
            OracleKind::FixtureState,
            OracleKind::Focus,
            OracleKind::ZOrder,
            OracleKind::NoLeakedInput,
        ],
    );
    execute_case(case, |evidence| {
        // No page field starts with the focus.
        let html = standalone_fixture_html().replace(" autofocus", "");
        let mut fixture = launch_browser_with_html(spec, &scenario, html);
        *evidence = recording_evidence(fixture.driver.recording_dir());
        web_element_token(&mut fixture, "txt-input");
        run_with_background_oracles(&mut fixture, |fixture| {
            let window = |fixture: &mut BrowserFixture| {
                fixture.driver.call(
                    "get_window_state",
                    serde_json::json!({
                        "pid": fixture.pid as i64,
                        "window_id": fixture.window_id,
                    }),
                )
            };
            let click = |fixture: &mut BrowserFixture, token: &str| {
                let clicked = fixture.driver.call(
                    "click",
                    serde_json::json!({
                        "pid": fixture.pid as i64,
                        "element_token": token,
                        "delivery_mode": "background",
                    }),
                );
                assert!(!clicked.is_error(), "element click: {}", clicked.raw);
            };
            let click_address_bar = |fixture: &mut BrowserFixture| {
                let snapshot = window(fixture);
                let (index, ..) = native_omnibox(&snapshot);
                click(fixture, snapshot.element_token(index));
            };
            let type_text = |fixture: &mut BrowserFixture, text: &str| {
                fixture.driver.call(
                    "type_text",
                    serde_json::json!({
                        "pid": fixture.pid as i64,
                        "window_id": fixture.window_id,
                        "text": text,
                    }),
                )
            };
            let page_value = |fixture: &BrowserFixture| {
                let page = cdp_page_websocket_for_url(fixture.cdp_port, fixture.server.page_url());
                harness_cdp_call_at_url(
                    &page,
                    "Runtime.evaluate",
                    serde_json::json!({
                        "expression": "document.getElementById('txt-input').value",
                        "returnByValue": true,
                    }),
                )["result"]["value"]
                    .as_str()
                    .expect("page field value")
                    .to_owned()
            };
            let page_has =
                |fixture: &BrowserFixture, text: &str| page_value(fixture).contains(text);
            let wait_for_page_value = |fixture: &BrowserFixture, expected: &str| {
                let deadline = Instant::now() + Duration::from_secs(3);
                loop {
                    let value = page_value(fixture);
                    if value == expected {
                        return;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "page field holds {value:?}, not {expected:?}"
                    );
                    thread::sleep(Duration::from_millis(50));
                }
            };

            // Unfinished text in the address bar, written by name, and the focus there.
            let draft = "zqx-unfinished";
            let snapshot = window(fixture);
            let (index, ..) = native_omnibox(&snapshot);
            let drafted = fixture.driver.call(
                "set_value",
                serde_json::json!({
                    "pid": fixture.pid as i64,
                    "window_id": fixture.window_id,
                    "element_token": snapshot.element_token(index),
                    "value": draft,
                }),
            );
            assert!(!drafted.is_error(), "address bar draft: {}", drafted.raw);
            wait_for_native_omnibox_value(fixture, draft);
            click_address_bar(fixture);

            // A press on a button leaves the keyboard in the address bar.
            let button = web_element_token(fixture, "Increment");
            click(fixture, &button);
            let refused = type_text(fixture, "after-a-button");
            assert!(refused.is_error(), "sent to another field: {}", refused.raw);
            assert_eq!(
                refused.structured()["reason"],
                "target_focus_unconfirmed",
                "{}",
                refused.raw
            );
            // Late keys would show by now.
            thread::sleep(Duration::from_millis(500));
            wait_for_native_omnibox_value(fixture, draft);
            wait_for_page_value(fixture, "");

            let field = web_element_token(fixture, "txt-input");
            click(fixture, &field);
            let first = "page-field-only";
            let typed = type_text(fixture, first);
            assert!(!typed.is_error(), "type_text: {}", typed.raw);
            assert_eq!(typed.action_effect(), Some("unverifiable"), "{}", typed.raw);
            wait_for_page_value(fixture, first);
            wait_for_native_omnibox_value(fixture, draft);

            // The address bar has the focus again, and the page field is named by its x,y.
            click_address_bar(fixture);
            let (x, y) = element_center(fixture, "txt-input");
            let typed = fixture.driver.call(
                "type_text",
                serde_json::json!({
                    "pid": fixture.pid as i64,
                    "window_id": fixture.window_id,
                    "x": x,
                    "y": y,
                    "text": "Q",
                }),
            );
            assert!(!typed.is_error(), "type_text at x,y: {}", typed.raw);
            assert_eq!(typed.action_effect(), Some("unverifiable"), "{}", typed.raw);
            let deadline = Instant::now() + Duration::from_secs(3);
            // The click put the caret somewhere in the field's text.
            while !page_has(fixture, "Q") {
                assert!(Instant::now() < deadline, "x,y text missed the page field");
                thread::sleep(Duration::from_millis(50));
            }
            wait_for_native_omnibox_value(fixture, draft);

            click_address_bar(fixture);
            let wanted = "zqx-address";
            let typed = type_text(fixture, wanted);
            assert!(!typed.is_error(), "address bar text: {}", typed.raw);
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                let (_, _, _, value) = native_omnibox(&window(fixture));
                if value.contains(wanted) {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "address bar holds {value:?}, without {wanted:?}"
                );
                thread::sleep(Duration::from_millis(50));
            }
            assert!(
                !page_has(fixture, wanted),
                "address bar text reached the page"
            );

            Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
        })
    });
}

/// #5484: a background pixel click on web content lands at the requested
/// point. An accessibility press on the element the point hit-tests to drops
/// the coordinates, so a canvas saw no click, or one at its centre.
#[cfg(target_os = "macos")]
fn run_background_canvas_pixel_click(spec: &BrowserSpec) {
    let scenario = format!(
        "macos-{}-standalone-background-canvas-pixel-click",
        spec.name
    );
    let case = CaseSpec::delivered(
        scenario.clone(),
        spec.name.clone(),
        "standalone-chromium",
        "background_canvas_pixel_click",
        Targeting::Px,
        Delivery::Background,
        Scope::Window,
        DriverRoute::MacosCgEventPid,
        vec![
            OracleKind::FixtureState,
            OracleKind::Focus,
            OracleKind::ZOrder,
            OracleKind::NoLeakedInput,
        ],
    );
    execute_case(case, |evidence| {
        let mut fixture = launch_browser_with_html(spec, &scenario, standalone_canvas_html());
        *evidence = recording_evidence(fixture.driver.recording_dir());
        wait_for_text(&fixture.server, "canvas-point", "canvas=idle");
        let session = format!("standalone-canvas-click-{}", fixture.pid);
        run_with_background_oracles(&mut fixture, |fixture| {
            // Click at a fraction of the window screenshot and check the
            // canvas saw that point, converted to viewport coordinates.
            let click_at = |fixture: &mut BrowserFixture, nth: usize, fx: f64, fy: f64| {
                let state = fixture.driver.call(
                    "get_window_state",
                    serde_json::json!({
                        "pid": fixture.pid as i64,
                        "window_id": fixture.window_id,
                        "session": session,
                    }),
                );
                assert!(!state.is_error(), "window capture: {}", state.raw);
                let shot = state.structured();
                let number = |key: &str| {
                    shot[key]
                        .as_f64()
                        .unwrap_or_else(|| panic!("window capture has no {key}: {}", state.raw))
                };
                let scale = number("screenshot_scale");
                let x = (number("screenshot_width") * fx).round();
                let y = (number("screenshot_height") * fy).round();
                let click = fixture.driver.call(
                    "click",
                    serde_json::json!({
                        "session": session,
                        "pid": fixture.pid as i64,
                        "window_id": fixture.window_id,
                        "x": x,
                        "y": y,
                        "capture_id": shot["capture_id"].as_str().expect("capture_id"),
                        "delivery_mode": "background",
                    }),
                );
                assert!(!click.is_error(), "canvas click: {}", click.raw);
                assert_eq!(
                    click.action_delivery_mode(),
                    Some("background"),
                    "{}",
                    click.raw
                );
                let prefix = format!("canvas={nth}:");
                let deadline = Instant::now() + Duration::from_secs(3);
                let seen = loop {
                    let seen = fixture.server.text("canvas-point").unwrap_or_default();
                    if let Some(seen) = seen.strip_prefix(&prefix) {
                        break seen.to_owned();
                    }
                    assert!(
                        Instant::now() < deadline,
                        "the canvas saw no click {nth} ({seen}): {}",
                        click.raw
                    );
                    thread::sleep(Duration::from_millis(50));
                };
                let numbers = seen
                    .split(['@', ','])
                    .map(|part| part.parse::<f64>().expect("canvas report"))
                    .collect::<Vec<_>>();
                let [client_x, client_y, inset_x, inset_y] = numbers[..] else {
                    panic!("canvas report {seen}");
                };
                // The viewport sits at the bottom of the window, centred
                // across its side borders, so its origin in the window is
                // (inset_x / 2, inset_y) in points.
                let (want_x, want_y) = (x / scale - inset_x / 2.0, y / scale - inset_y);
                assert!(
                    (client_x - want_x).abs() <= 8.0 && (client_y - want_y).abs() <= 8.0,
                    "click {nth} at screenshot ({x}, {y}) reached viewport ({client_x}, \
                     {client_y}), not ({want_x}, {want_y}): {}",
                    click.raw
                );
            };
            // Two points away from the canvas centre (50%, 70% of the
            // viewport), where an accessibility press would land.
            click_at(fixture, 1, 0.25, 0.6);
            click_at(fixture, 2, 0.75, 0.9);
            Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
        })
    });
}

/// A background pixel click at a fraction of a fresh window screenshot.
#[cfg(target_os = "macos")]
fn background_click_at(
    fixture: &mut BrowserFixture,
    session: &str,
    fx: f64,
    fy: f64,
) -> ToolResponse {
    let state = fixture.driver.call(
        "get_window_state",
        serde_json::json!({
            "pid": fixture.pid as i64,
            "window_id": fixture.window_id,
            "session": session,
        }),
    );
    assert!(!state.is_error(), "window capture: {}", state.raw);
    let shot = state.structured();
    let number = |key: &str| {
        shot[key]
            .as_f64()
            .unwrap_or_else(|| panic!("window capture has no {key}: {}", state.raw))
    };
    let click = fixture.driver.call(
        "click",
        serde_json::json!({
            "session": session,
            "pid": fixture.pid as i64,
            "window_id": fixture.window_id,
            "x": (number("screenshot_width") * fx).round(),
            "y": (number("screenshot_height") * fy).round(),
            "capture_id": shot["capture_id"].as_str().expect("capture_id"),
            "delivery_mode": "background",
        }),
    );
    assert!(!click.is_error(), "background pixel click: {}", click.raw);
    click
}

/// #7696: a background pixel click on an item of an open web popup (a list
/// box result, a date picker's day) presses that item through accessibility:
/// a routed pointer click closes such popups without choosing. A link in a
/// plain list is not a popup item and keeps the pixel click (#5484).
#[cfg(target_os = "macos")]
fn run_background_web_popup_pixel_click(spec: &BrowserSpec) {
    let scenario = format!(
        "macos-{}-standalone-background-web-popup-pixel-click",
        spec.name
    );
    let case = CaseSpec::delivered(
        scenario.clone(),
        spec.name.clone(),
        "standalone-chromium",
        "background_web_popup_pixel_click",
        Targeting::Px,
        Delivery::Background,
        Scope::Window,
        DriverRoute::MacosAxAction,
        vec![
            OracleKind::FixtureState,
            OracleKind::Focus,
            OracleKind::ZOrder,
            OracleKind::NoLeakedInput,
        ],
    );
    execute_case(case, |evidence| {
        let mut fixture = launch_browser_with_html(spec, &scenario, standalone_web_popup_html());
        *evidence = recording_evidence(fixture.driver.recording_dir());
        wait_for_text(&fixture.server, "popup-listbox-state", "listbox=open");
        // Chrome builds the page's accessibility tree on the first reads.
        web_element_token(&mut fixture, "Result two");
        let session = format!("standalone-web-popup-click-{}", fixture.pid);
        run_with_background_oracles(&mut fixture, |fixture| {
            let result = background_click_at(fixture, &session, 1.0 / 6.0, 0.75);
            assert_eq!(
                result.action_route(),
                Some("accessibility"),
                "{}",
                result.raw
            );
            assert_ne!(
                result.action_effect(),
                Some("suspected_noop"),
                "{}",
                result.raw
            );
            wait_for_text(&fixture.server, "popup-listbox-state", "listbox=result-two");

            let day = background_click_at(fixture, &session, 0.5, 0.75);
            assert_eq!(day.action_route(), Some("accessibility"), "{}", day.raw);
            assert_ne!(day.action_effect(), Some("suspected_noop"), "{}", day.raw);
            wait_for_text(&fixture.server, "popup-date-state", "date=15");

            let plain = background_click_at(fixture, &session, 5.0 / 6.0, 0.75);
            assert_ne!(
                plain.action_route(),
                Some("accessibility"),
                "a link outside a popup keeps the pixel click: {}",
                plain.raw
            );
            wait_for_text(&fixture.server, "popup-plain-state", "plain=clicked");

            Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
        })
    });
}

/// #7292: a background pixel click that changes the page's route leaves its
/// renderer alive. Chromium takes the click's time from the event and crashes
/// on a same-document navigation whose click looks older than the page.
#[cfg(target_os = "macos")]
fn run_background_route_change_click(spec: &BrowserSpec) {
    let scenario = format!(
        "macos-{}-standalone-background-route-change-click",
        spec.name
    );
    let case = CaseSpec::delivered(
        scenario.clone(),
        spec.name.clone(),
        "standalone-chromium",
        "background_route_change_click",
        Targeting::Px,
        Delivery::Background,
        Scope::Window,
        DriverRoute::MacosCgEventPid,
        vec![
            OracleKind::FixtureState,
            OracleKind::Focus,
            OracleKind::ZOrder,
            OracleKind::NoLeakedInput,
        ],
    );
    execute_case(case, |evidence| {
        let mut fixture = launch_browser_with_html(spec, &scenario, standalone_route_change_html());
        *evidence = recording_evidence(fixture.driver.recording_dir());
        wait_for_text(&fixture.server, "route-state", "routes=0");
        let session = format!("standalone-route-change-click-{}", fixture.pid);
        run_with_background_oracles(&mut fixture, |fixture| {
            let load = fixture.server.text("route-load").expect("page load id");
            // Every route after the first also needs the renderer to have
            // outlived the one before.
            for (nth, (kind, fx)) in [("hash", 0.25), ("push", 0.75), ("hash", 0.25)]
                .into_iter()
                .enumerate()
            {
                let click = background_click_at(fixture, &session, fx, 0.75);
                assert_ne!(
                    click.action_route(),
                    Some("accessibility"),
                    "an accessibility press carries no event time: {}",
                    click.raw
                );
                let expected = format!("routes={} {kind} current", nth + 1);
                wait_for_text(&fixture.server, "route-state", &expected);
            }
            assert_eq!(
                fixture.server.text("route-load").as_deref(),
                Some(load.as_str()),
                "the page was reloaded, so its renderer did not survive"
            );

            Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
        })
    });
}

/// #7664: a web menu button draws its menu in the page, so a background click
/// and a background Down both open it in a covered window and raise nothing.
/// Down on a `<select>` there would raise the window and stays refused.
#[cfg(target_os = "macos")]
fn run_background_web_menu_button(spec: &BrowserSpec) {
    let scenario = format!("macos-{}-standalone-background-web-menu-button", spec.name);
    let case = CaseSpec::delivered(
        scenario.clone(),
        spec.name.clone(),
        "standalone-chromium",
        "background_web_menu_button",
        Targeting::Ax,
        Delivery::Background,
        Scope::Window,
        DriverRoute::MacosCgEventPid,
        vec![
            OracleKind::FixtureState,
            OracleKind::Focus,
            OracleKind::ZOrder,
            OracleKind::NoLeakedInput,
        ],
    );
    execute_case(case, |evidence| {
        let mut fixture =
            launch_browser_with_html(spec, &scenario, standalone_web_menu_button_html());
        *evidence = recording_evidence(fixture.driver.recording_dir());
        wait_for_text(&fixture.server, "menu-opened", "opened=0");
        // Chrome builds the page's accessibility tree on the first reads.
        web_element_token(&mut fixture, "Page actions");
        run_with_background_oracles(&mut fixture, |fixture| {
            let act = |fixture: &mut BrowserFixture, tool: &str, label: &str| {
                let mut args = serde_json::json!({
                    "pid": fixture.pid as i64,
                    "window_id": fixture.window_id,
                    "element_token": web_element_token(fixture, label),
                    "delivery_mode": "background",
                });
                if tool == "press_key" {
                    args["key"] = serde_json::json!("down");
                }
                fixture.driver.call(tool, args)
            };

            let select = act(fixture, "press_key", "Real select");
            assert!(select.is_error(), "Down on a <select>: {}", select.raw);
            assert_eq!(
                select.structured()["reason"],
                "popup_menu_would_raise_window",
                "{}",
                select.raw
            );

            for (tool, state) in [
                ("click", "opened=1"),
                ("click", "opened=1 closed"),
                ("press_key", "opened=2"),
            ] {
                let sent = act(fixture, tool, "Page actions");
                assert!(!sent.is_error(), "{tool} on a menu button: {}", sent.raw);
                wait_for_text(&fixture.server, "menu-opened", state);
            }

            Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
        })
    });
}

fn start_prepare_recording(driver: &mut McpDriver, spec: &BrowserSpec) {
    // These cases record a newly launched Helium window before the background
    // sentinel takes focus. Allow its first macOS AX walk to finish so the
    // recorder can also capture the after state on the same worker.
    if cfg!(target_os = "macos") && spec.name == "helium" {
        driver.set_behavior_recording_state_timeout_ms(5_000);
    }
    driver.start_behavior_recording();
}

fn run_prepare_isolated_launch(spec: &BrowserSpec) {
    let scenario = format!(
        "{}-{}-standalone-prepare-isolated",
        std::env::consts::OS,
        spec.name
    );
    execute_case(prepare_isolated_case(&spec.name), |evidence| {
        // Pid-free launch selects the system Chrome/Edge installation. Use
        // Helium's existing PID to prove isolated launch of this exact product.
        let seed = (spec.name == "helium")
            .then(|| launch_unprepared_browser(spec, &format!("{scenario}-seed")));
        let target_server = BrowserFixtureServer::start(&standalone_fixture_html());
        let driver_profiles = driver_profile_root();
        let profiles_before = profile_entries(&driver_profiles);
        let mut driver = spawn_driver(&scenario);
        *evidence = recording_evidence(driver.recording_dir());

        let session = format!("standalone-prepare-{}", spec.name);
        let started = driver.call("start_session", serde_json::json!({ "session": session }));
        assert!(!started.is_error(), "start_session failed: {}", started.raw);
        start_prepare_recording(&mut driver, spec);

        let mut request = serde_json::json!({
            "session": session,
            "allow_launch": true,
            "profile": {"mode": "isolated_new"},
        });
        if let Some(fixture) = seed.as_ref() {
            request["pid"] = serde_json::json!(fixture.pid as i64);
        }
        let prepared = driver.call("browser_prepare", request);
        assert_eq!(prepared.structured()["status"], "ok", "{}", prepared.raw);
        assert_eq!(
            prepared.structured()["action"],
            "launched_isolated_browser",
            "{}",
            prepared.raw
        );
        assert_eq!(
            prepared.structured()["side_effects"]["launched_browser"],
            true
        );
        assert_eq!(
            prepared.structured()["side_effects"]["created_profile"],
            true
        );
        let prepared_json = prepared.raw.to_string();
        assert!(
            !prepared_json.contains(&driver_profiles.display().to_string()),
            "browser_prepare disclosed its private profile path: {}",
            prepared.raw
        );

        let prepared_pid = prepared.structured()["prepared_pid"]
            .as_u64()
            .expect("prepared browser pid") as u32;
        #[cfg(target_os = "windows")]
        assert_windows_isolated_browser_token(prepared_pid);
        let (prepared_window_id, state) =
            wait_for_exact_browser_binding(&mut driver, prepared_pid, &session)
                .expect("isolated browser did not expose an exactly bindable window");
        let target = state.structured()["target_id"]
            .as_str()
            .expect("prepared target id")
            .to_owned();
        let tab = state.structured()["tabs"]
            .as_array()
            .and_then(|tabs| tabs.iter().find(|tab| tab["active"] == true))
            .and_then(|tab| tab["tab_id"].as_str())
            .expect("prepared active tab")
            .to_owned();
        cdp(
            &mut driver,
            &session,
            &target,
            &tab,
            "Page.navigate",
            serde_json::json!({"url":target_server.page_url()}),
        );
        wait_for_observed(&target_server, "WEB_HARNESS_MARKER_v1");

        let target_window = TargetWindow {
            pid: prepared_pid,
            native_id: prepared_window_id,
        };
        let sentinel = ForegroundSentinel::launch(&mut driver);
        sentinel
            .assert_background_posture(target_window)
            .expect("establish isolated browser background posture");
        sentinel
            .prepare_background_observation(&mut driver, target_window)
            .expect("restore isolated browser background posture");
        let (mut observation, passed) = sentinel
            .observe_background(target_window, || {
                evaluate(&mut driver, &session, &target, &tab, INCREMENT);
                wait_for_text(&target_server, "lbl-counter", "counter=1");
                Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
            })
            .expect("observe isolated browser desktop effects");
        observation.passed_oracles.extend(passed);

        let ended = driver.call("end_session", serde_json::json!({ "session": session }));
        assert!(!ended.is_error(), "end_session failed: {}", ended.raw);
        wait_for_pid_windows_to_close(&mut driver, prepared_pid);
        let profile_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if profile_entries(&driver_profiles) == profiles_before {
                break;
            }
            assert!(
                Instant::now() < profile_deadline,
                "isolated_new profile remained after end_session"
            );
            thread::sleep(Duration::from_millis(100));
        }
        observation
    });
}

#[cfg(not(target_os = "macos"))]
fn run_existing_profile_standard_refusal(spec: &BrowserSpec) {
    let scenario = format!(
        "{}-{}-standalone-existing-profile-standard-refusal",
        std::env::consts::OS,
        spec.name
    );
    execute_case(
        refusal_case(
            &spec.name,
            "browser_prepare_existing_profile_standard_refusal",
            RefusalCode::BrowserConsentRequired,
        ),
        |evidence| {
            // Fixture discovery, posture, and evidence capture are protected
            // desktop operations in their own right. Keep those on the
            // explicitly unrestricted disposable-test driver, then use a
            // separate standard daemon solely as the authorization subject.
            let mut fixture = launch_browser(spec, &scenario);
            let mut standard_driver =
                spawn_standard_driver(&format!("{scenario}-authorization-subject"));
            fixture.driver.start_behavior_recording();
            *evidence = recording_evidence(fixture.driver.recording_dir());
            run_with_background_oracles(&mut fixture, |fixture| {
                let session = format!("standalone-standard-refusal-{}", fixture.pid);
                let started = standard_driver
                    .call("start_session", serde_json::json!({ "session": session }));
                assert!(!started.is_error(), "start_session failed: {}", started.raw);

                let refused = standard_driver.call(
                    "browser_prepare",
                    serde_json::json!({
                        "pid": fixture.pid as i64,
                        "window_id": fixture.window_id,
                        "session": session,
                        "strategy": {"kind": "existing_profile"},
                    }),
                );
                assert_eq!(
                    refused.structured()["refusal"]["code"],
                    "browser_consent_required",
                    "{}",
                    refused.raw
                );
                assert_eq!(
                    refused.structured()["refusal"]["detail"]["permission_mode"],
                    "standard",
                    "{}",
                    refused.raw
                );
                wait_for_text(&fixture.server, "lbl-counter", "counter=0");
                let observation = Observation::refused(
                    RefusalCode::BrowserConsentRequired,
                    vec![OracleKind::FixtureState],
                    refused.text(),
                    Evidence::default(),
                );
                let ended =
                    standard_driver.call("end_session", serde_json::json!({ "session": session }));
                assert!(!ended.is_error(), "end_session failed: {}", ended.raw);
                observation
            })
        },
    );
}

fn run_existing_profile_attach(spec: &BrowserSpec) {
    let scenario = format!(
        "{}-{}-standalone-existing-profile",
        std::env::consts::OS,
        spec.name
    );
    execute_case(
        case(&spec.name, "browser_prepare_existing_profile"),
        |evidence| {
            let mut fixture = launch_browser(spec, &scenario);
            *evidence = recording_evidence(fixture.driver.recording_dir());
            let session = format!("standalone-existing-profile-{}", fixture.pid);
            run_with_background_oracles(&mut fixture, |fixture| {
                let started = fixture
                    .driver
                    .call("start_session", serde_json::json!({ "session": session }));
                assert!(!started.is_error(), "start_session failed: {}", started.raw);

                fixture.driver.start_behavior_recording();
                let prepared = fixture.driver.call(
                    "browser_prepare",
                    serde_json::json!({
                        "pid": fixture.pid as i64,
                        "window_id": fixture.window_id,
                        "session": session,
                        "strategy": {"kind": "existing_profile"},
                    }),
                );
                assert_eq!(prepared.structured()["status"], "ok", "{}", prepared.raw);
                assert_eq!(
                    prepared.structured()["action"],
                    "attached_existing_profile",
                    "{}",
                    prepared.raw
                );
                assert_eq!(
                    prepared.structured()["side_effects"],
                    serde_json::json!({"launched_browser": false, "created_profile": false}),
                    "{}",
                    prepared.raw
                );
                let public_result = prepared.raw.to_string();
                assert!(!public_result.contains("ws://"), "{}", prepared.raw);
                assert!(
                    !public_result.contains(&fixture._profile.path().display().to_string()),
                    "{}",
                    prepared.raw
                );

                let state = fixture.driver.call(
                    "get_browser_state",
                    serde_json::json!({
                        "pid": fixture.pid as i64,
                        "window_id": fixture.window_id,
                        "session": session,
                    }),
                );
                assert_eq!(
                    state.structured()["binding_quality"],
                    "exact",
                    "{}",
                    state.raw
                );
                let target = state.structured()["target_id"]
                    .as_str()
                    .expect("existing-profile target")
                    .to_owned();
                let tab = state.structured()["tabs"]
                    .as_array()
                    .and_then(|tabs| tabs.iter().find(|tab| tab["active"] == true))
                    .and_then(|tab| tab["tab_id"].as_str())
                    .expect("existing-profile active tab")
                    .to_owned();
                evaluate(&mut fixture.driver, &session, &target, &tab, INCREMENT);
                wait_for_text(&fixture.server, "lbl-counter", "counter=1");

                let ended = fixture
                    .driver
                    .call("end_session", serde_json::json!({ "session": session }));
                assert!(!ended.is_error(), "end_session failed: {}", ended.raw);
                let windows = fixture
                    .driver
                    .call("list_windows", serde_json::json!({"pid": fixture.pid}));
                assert!(
                    windows.structured()["windows"]
                        .as_array()
                        .is_some_and(|windows| windows.iter().any(|window| {
                            window["window_id"].as_u64() == Some(fixture.window_id)
                        })),
                    "ending the session must not close the user-owned browser: {}",
                    windows.raw
                );

                Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
            })
        },
    );
}

/// Only the user can turn remote debugging on. The refusal names their step
/// and leaves the browser as it was.
fn run_remote_debugging_off(spec: &BrowserSpec) {
    let scenario = format!(
        "{}-{}-standalone-remote-debugging-off",
        std::env::consts::OS,
        spec.name
    );
    execute_case(
        refusal_case(
            &spec.name,
            "browser_prepare_remote_debugging_off",
            RefusalCode::BrowserRequiresSetup,
        ),
        |evidence| {
            let mut fixture = launch_unprepared_browser(spec, &scenario);
            *evidence = recording_evidence(fixture.driver.recording_dir());
            start_prepare_recording(&mut fixture.driver, spec);
            let session = format!("standalone-remote-debugging-off-{}", fixture.pid);
            let started = fixture
                .driver
                .call("start_session", serde_json::json!({ "session": session }));
            assert!(!started.is_error(), "start_session failed: {}", started.raw);
            run_with_background_oracles(&mut fixture, |fixture| {
                let refused = fixture.driver.call(
                    "browser_prepare",
                    serde_json::json!({
                        "pid": fixture.pid as i64,
                        "window_id": fixture.window_id,
                        "session": session,
                        "strategy": {"kind": "existing_profile"},
                    }),
                );
                assert_remote_debugging_off(&refused);
                assert!(!fixture._profile.path().join("DevToolsActivePort").exists());
                let windows = fixture
                    .driver
                    .call("list_windows", serde_json::json!({"pid": fixture.pid}));
                assert_eq!(
                    windows.structured()["windows"].as_array().map(Vec::len),
                    Some(1),
                    "{}",
                    windows.raw
                );
                Observation::refused(
                    RefusalCode::BrowserRequiresSetup,
                    vec![OracleKind::FixtureState],
                    refused.text(),
                    Evidence::default(),
                )
            })
        },
    );
}

fn assert_remote_debugging_off(refused: &ToolResponse) {
    let refusal = &refused.structured()["refusal"];
    assert_eq!(refusal["code"], "browser_requires_setup", "{}", refused.raw);
    assert_eq!(
        refusal["detail"]["reason"], "remote_debugging_off",
        "{}",
        refused.raw
    );
    let message = refusal["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("://inspect/#remote-debugging"),
        "{}",
        refused.raw
    );
}

#[cfg(target_os = "linux")]
fn run_generic_wayland_existing_profile_refusal(spec: &BrowserSpec) {
    assert!(
        std::env::var_os("WAYLAND_DISPLAY").is_some()
            && std::env::var("CUA_E2E_WAYLAND_SESSION").as_deref() == Ok("generic"),
        "the generic-Wayland refusal row requires its explicit native-Wayland lane"
    );
    assert!(
        platform_linux::wayland::shell_helper::trusted_window_ids_for_pid(std::process::id())
            .is_none(),
        "the generic-Wayland refusal row requires the attested GNOME helper to be unavailable"
    );
    let scenario = format!(
        "{}-{}-standalone-generic-wayland-existing-profile-refusal",
        std::env::consts::OS,
        spec.name
    );
    execute_case(
        refusal_case(
            &spec.name,
            "browser_prepare_existing_profile_generic_wayland",
            RefusalCode::BrowserRequiresSetup,
        ),
        |evidence| {
            let mut driver = spawn_driver(&scenario);
            let server = BrowserFixtureServer::start(&standalone_fixture_html());
            let profile = browser_profile("cua-e2e-generic-wayland-browser-");
            let mut command = command_for_unprepared_browser(
                spec,
                profile.path(),
                server.page_url(),
                TEST_BROWSER_INITIAL_POSITION,
            );
            let child = spawn_in_job(&mut command).expect("launch generic Wayland browser");
            let pid = child.id();
            driver.reaper().push(child);
            driver.reaper().track_pid(pid);
            wait_for_observed(&server, "WEB_HARNESS_MARKER_v1");

            let windows = driver.call("list_windows", serde_json::json!({"pid": pid}));
            let opaque_window = windows.structured()["windows"]
                .as_array()
                .and_then(|windows| windows.iter().find(|window| window["pid"] == pid))
                .unwrap_or_else(|| {
                    panic!(
                        "generic Wayland did not expose the browser's opaque native window: {}",
                        windows.raw
                    )
                });
            let opaque_unattested_window_id = opaque_window["window_id"]
                .as_u64()
                .expect("opaque generic Wayland window id");
            assert!(
                opaque_window["z_index"].is_null(),
                "generic Wayland must not treat an AT-SPI window as compositor-attested: {}",
                windows.raw
            );

            let sentinel = ForegroundSentinel::launch(&mut driver);
            *evidence = recording_evidence(driver.recording_dir());
            driver.start_behavior_recording();
            let (mut observation, passed) = sentinel
                .observe_desktop(|| {
                    let session = format!("generic-wayland-refusal-{pid}");
                    let started =
                        driver.call("start_session", serde_json::json!({ "session": session }));
                    assert!(!started.is_error(), "start_session failed: {}", started.raw);
                    let refused = driver.call(
                        "browser_prepare",
                        serde_json::json!({
                            "pid": pid as i64,
                            "window_id": opaque_unattested_window_id,
                            "session": session,
                            "strategy": {"kind": "existing_profile"},
                        }),
                    );
                    assert_remote_debugging_off(&refused);
                    wait_for_text(&server, "lbl-counter", "counter=0");
                    Observation::refused(
                        RefusalCode::BrowserRequiresSetup,
                        vec![OracleKind::FixtureState],
                        refused.text(),
                        Evidence::default(),
                    )
                })
                .expect("observe generic Wayland refusal desktop effects");
            observation.passed_oracles.extend(passed);
            observation
        },
    );
}

fn run_multi_tab(spec: &BrowserSpec) {
    let scenario = format!(
        "{}-{}-standalone-multi-tab",
        std::env::consts::OS,
        spec.name
    );
    execute_case(case(&spec.name, "multi_tab_exact_binding"), |evidence| {
        let mut fixture = launch_browser(spec, &scenario);
        *evidence = recording_evidence(fixture.driver.recording_dir());
        let session = format!("standalone-multi-tab-{}", fixture.pid);
        let _ = bind(&mut fixture, &session);
        // The journal keeps the entire history. Publish the loaded URL so
        // the first document cannot satisfy the post-navigation wait.
        let second_html = standalone_fixture_html()
            .replace(
                "<title>cua-driver Web Harness</title>",
                r#"<title>cua-driver Background Harness</title>
                <script>
                  window.addEventListener("load", () => {
                    document.querySelector('[data-cua-id="page-marker"]').textContent = location.href;
                  });
                </script>"#,
            )
            .replace(
                "</style>",
                "body { background: rgb(18, 171, 52) !important; }</style>",
            );
        let second_server = BrowserFixtureServer::start(&second_html);
        let created = harness_cdp_call(
            fixture.cdp_port,
            "Target.createTarget",
            serde_json::json!({
                "url": second_server.page_url(),
                "newWindow": false,
                "background": true,
            }),
        );
        assert!(created["targetId"].is_string(), "{created}");
        wait_for_observed(&second_server, second_server.page_url());

        // The multi-tab fixture launches Chromium with a non-1 device scale so
        // screenshot/coordinate parity is exercised consistently in headful
        // Chrome and Edge. Verify the launch flag reached this exact tab before
        // starting the background sentinel.
        let background_ws = cdp_page_websocket_for_url(fixture.cdp_port, second_server.page_url());
        let device_scale = harness_cdp_call_at_url(
            &background_ws,
            "Runtime.evaluate",
            serde_json::json!({
                "expression": "window.devicePixelRatio",
                "returnByValue": true,
            }),
        )["result"]["value"]
            .as_f64()
            .expect("background tab device scale factor");
        assert!((device_scale - 2.0).abs() < f64::EPSILON, "{device_scale}");

        // Establish a deterministic selected-tab baseline before the
        // foreground sentinel starts. Chromium does not consistently honor
        // createTarget(background=true) on every host, but Page.bringToFront
        // reliably selects the fixture tab. No browser action below this
        // setup point may activate a target.
        bring_harness_page_to_front(fixture.cdp_port, fixture.server.page_url());

        // Begin the background proof only after Chromium has honored the
        // explicit selected-tab setup and the first fixture is observably
        // active.
        let setup_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let foreground_visibility =
                harness_page_visibility(fixture.cdp_port, fixture.server.page_url());
            let background_visibility =
                harness_page_visibility(fixture.cdp_port, second_server.page_url());
            if foreground_visibility == "visible" && background_visibility == "hidden" {
                break;
            }
            assert!(
                Instant::now() < setup_deadline,
                "fixture setup did not select the first tab: foreground={foreground_visibility}, background={background_visibility}"
            );
            thread::sleep(Duration::from_millis(100));
        }

        run_with_background_oracles(&mut fixture, |fixture| {
            let deadline = Instant::now() + Duration::from_secs(5);
            let rebound = loop {
                let state = fixture.driver.call(
                    "get_browser_state",
                    serde_json::json!({
                        "pid": fixture.pid as i64,
                        "window_id": fixture.window_id,
                        "session": session,
                    }),
                );
                if state.structured()["status"] == "ok"
                    && state.structured()["tabs"]
                        .as_array()
                        .is_some_and(|tabs| tabs.len() >= 2)
                {
                    break state;
                }
                assert!(
                    Instant::now() < deadline,
                    "multi-tab bind did not enumerate both tabs: {}",
                    state.raw
                );
                thread::sleep(Duration::from_millis(100));
            };
            assert_eq!(rebound.structured()["binding_quality"], "exact");
            let target = rebound.structured()["target_id"]
                .as_str()
                .expect("multi-tab target")
                .to_owned();
            let tabs = rebound.structured()["tabs"]
                .as_array()
                .expect("multi-tab list");
            let background_tab = tabs
                .iter()
                .find(|tab| tab["url"] == second_server.page_url())
                .and_then(|tab| tab["tab_id"].as_str())
                .expect("inactive second tab")
                .to_owned();

            let navigated_url = format!("{}?background=navigated", second_server.page_url());
            cdp(
                &mut fixture.driver,
                &session,
                &target,
                &background_tab,
                "Page.navigate",
                serde_json::json!({"url":navigated_url}),
            );
            wait_for_observed(&second_server, &navigated_url);
            let viewport = evaluate(
                &mut fixture.driver,
                &session,
                &target,
                &background_tab,
                "[location.href, innerWidth, innerHeight]",
            );
            assert_eq!(viewport[0], navigated_url);
            let image = cdp(
                &mut fixture.driver,
                &session,
                &target,
                &background_tab,
                "Page.captureScreenshot",
                serde_json::json!({"format":"png"}),
            );
            let screenshot_data = image["data"].as_str().expect("inactive-tab PNG data");
            let screenshot_bytes = base64::engine::general_purpose::STANDARD
                .decode(screenshot_data)
                .expect("decode inactive-tab PNG");
            let screenshot = image::load_from_memory(&screenshot_bytes)
                .expect("decode inactive-tab image")
                .to_rgba8();
            assert_eq!(
                screenshot.width() as f64,
                viewport[1].as_f64().unwrap() * device_scale
            );
            assert_eq!(
                screenshot.height() as f64,
                viewport[2].as_f64().unwrap() * device_scale
            );
            let pixel = screenshot.get_pixel(2, 2).0;
            assert!(
                pixel[0].abs_diff(18) <= 2
                    && pixel[1].abs_diff(171) <= 2
                    && pixel[2].abs_diff(52) <= 2,
                "screenshot did not come from the green inactive tab: rgba={pixel:?}"
            );
            evaluate(
                &mut fixture.driver,
                &session,
                &target,
                &background_tab,
                INCREMENT,
            );
            evaluate(&mut fixture.driver, &session, &target, &background_tab,
                "const input = document.getElementById('txt-input'); input.value = 'inactive-tab'; input.dispatchEvent(new Event('input', {bubbles:true}))");
            wait_for_text(&second_server, "lbl-counter", "counter=1");
            wait_for_value(&second_server, "txt-input", "inactive-tab");
            wait_for_text(&fixture.server, "lbl-counter", "counter=0");
            wait_for_value(&fixture.server, "txt-input", "");

            let verified = fixture.driver.call(
                "get_browser_state",
                serde_json::json!({
                    "pid": fixture.pid as i64,
                    "window_id": fixture.window_id,
                    "session": session,
                }),
            );
            let tabs = verified.structured()["tabs"]
                .as_array()
                .expect("verified multi-tab list");
            assert!(
                tabs.iter().any(|tab| {
                    tab["active"] == true && tab["url"] == fixture.server.page_url()
                }),
                "the first tab must remain selected: {}",
                verified.raw
            );
            assert!(
                tabs.iter()
                    .any(|tab| { tab["active"] == false && tab["url"] == navigated_url }),
                "the mutated second tab must remain unselected: {}",
                verified.raw
            );
            Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
        })
    });
}

fn run_same_title_tabs(spec: &BrowserSpec) {
    let scenario = format!(
        "{}-{}-standalone-same-title-tabs",
        std::env::consts::OS,
        spec.name
    );
    execute_case(case(&spec.name, "same_title_tab_selection"), |evidence| {
        let mut fixture = launch_browser(spec, &scenario);
        *evidence = recording_evidence(fixture.driver.recording_dir());
        let session = format!("standalone-same-title-{}", fixture.pid);
        let _ = bind(&mut fixture, &session);
        let second_server = BrowserFixtureServer::start(&standalone_fixture_html());
        let created = harness_cdp_call(
            fixture.cdp_port,
            "Target.createTarget",
            serde_json::json!({
                "url": second_server.page_url(),
                "newWindow": false,
                "background": true,
            }),
        );
        assert!(created["targetId"].is_string(), "{created}");
        wait_for_observed(&second_server, "WEB_HARNESS_MARKER_v1");
        bring_harness_page_to_front(fixture.cdp_port, fixture.server.page_url());

        run_with_background_oracles(&mut fixture, |fixture| {
            let urls = [fixture.server.page_url(), second_server.page_url()];
            let deadline = Instant::now() + Duration::from_secs(5);
            // The driver asks each tab for its `document.visibilityState`
            // while it binds, so read the same answer on both sides of the
            // call and use it only if it did not change in between.
            let (rebound, states) = loop {
                let before = settled_page_visibility(fixture.cdp_port, &urls);
                let state = fixture.driver.call(
                    "get_browser_state",
                    serde_json::json!({
                        "pid": fixture.pid as i64,
                        "window_id": fixture.window_id,
                        "session": session,
                    }),
                );
                let after: Vec<_> = urls
                    .iter()
                    .map(|url| harness_page_visibility(fixture.cdp_port, url))
                    .collect();
                let listed = state.structured()["tabs"]
                    .as_array()
                    .is_some_and(|tabs| tabs.len() >= 2);
                if listed && before == after {
                    break (state, before);
                }
                assert!(
                    Instant::now() < deadline,
                    "same-title bind failed: {} (visibility {before:?} then {after:?})",
                    state.raw
                );
                thread::sleep(Duration::from_millis(100));
            };
            assert_eq!(rebound.structured()["binding_quality"], "exact");
            let tabs = rebound.structured()["tabs"]
                .as_array()
                .expect("same-title tab list");
            for url in urls {
                assert!(
                    tabs.iter().any(|tab| tab["url"] == url),
                    "tab {url} missing: {}",
                    rebound.raw
                );
            }
            match sole_visible_url(&urls, &states) {
                // Both tabs have the same title, so only the one page that
                // says it is visible can tell which tab the window shows.
                Some(shown) => {
                    assert_eq!(
                        shown,
                        fixture.server.page_url(),
                        "expected the foreground fixture tab to be the sole visible tab \
                             (visibility {states:?}): {}",
                        rebound.raw
                    );
                    for tab in tabs {
                        assert_eq!(
                            tab["active"],
                            serde_json::json!(tab["url"] == shown),
                            "the tab that reports visible must be active and the other false \
                                 (visibility {states:?}): {}",
                            rebound.raw
                        );
                    }
                }
                // No page or several pages say they are visible, e.g. a
                // covered or headless window: the selection stays unknown.
                None => assert!(
                    tabs.iter().all(|tab| tab["active"].is_null()),
                    "same-title selection must be unknown instead of guessed \
                         (visibility {states:?}): {}",
                    rebound.raw
                ),
            }
            Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
        })
    });
}

fn browser_owned_permission_evidence_dir(spec: &BrowserSpec) -> (PathBuf, PathBuf) {
    let relative = PathBuf::from("capture-evidence").join(format!(
        "{}-{}-browser-owned-permission",
        std::env::consts::OS,
        spec.name
    ));
    let root = std::env::var_os("CUA_E2E_ARTIFACT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("cua-driver-browser-evidence"));
    let absolute = root.join(&relative);
    std::fs::create_dir_all(&absolute).expect("create browser-owned permission evidence directory");
    (absolute, relative)
}

fn browser_window_bounds(driver: &mut McpDriver, pid: u32, window_id: u64) -> (f64, f64, f64, f64) {
    let windows = driver.call("list_windows", serde_json::json!({"pid": pid as i64}));
    let bounds = windows.structured()["windows"]
        .as_array()
        .and_then(|windows| {
            windows
                .iter()
                .find(|window| window["window_id"].as_u64() == Some(window_id))
        })
        .map(|window| &window["bounds"])
        .unwrap_or_else(|| {
            panic!(
                "browser window {window_id} missing while collecting capture evidence: {}",
                windows.raw
            )
        });
    let value = |name: &str| {
        bounds[name]
            .as_f64()
            .unwrap_or_else(|| panic!("browser window bound {name:?} missing: {}", windows.raw))
    };
    (value("x"), value("y"), value("width"), value("height"))
}

fn load_capture(path: &Path) -> image::RgbaImage {
    image::open(path)
        .unwrap_or_else(|error| panic!("decode capture {}: {error}", path.display()))
        .to_rgba8()
}

fn desktop_window_crop(
    desktop_path: &Path,
    desktop: &ToolResponse,
    bounds: (f64, f64, f64, f64),
    output_size: (u32, u32),
) -> image::RgbaImage {
    let image = load_capture(desktop_path);
    let screen_width = desktop.structured()["screen_width"]
        .as_f64()
        .expect("desktop screen width");
    let screen_height = desktop.structured()["screen_height"]
        .as_f64()
        .expect("desktop screen height");
    let scale_x = f64::from(image.width()) / screen_width;
    let scale_y = f64::from(image.height()) / screen_height;
    let (x, y, width, height) = bounds;
    let left = (x * scale_x).round().max(0.0) as u32;
    let top = (y * scale_y).round().max(0.0) as u32;
    let width = (width * scale_x)
        .round()
        .max(1.0)
        .min(f64::from(image.width().saturating_sub(left))) as u32;
    let height = (height * scale_y)
        .round()
        .max(1.0)
        .min(f64::from(image.height().saturating_sub(top))) as u32;
    assert!(
        width > 0 && height > 0,
        "browser window bounds {bounds:?} are outside desktop capture {}x{}",
        image.width(),
        image.height()
    );
    let crop = image::imageops::crop_imm(&image, left, top, width, height).to_image();
    image::imageops::resize(
        &crop,
        output_size.0,
        output_size.1,
        image::imageops::FilterType::Triangle,
    )
}

fn capture_desktop_window_crop(
    driver: &mut McpDriver,
    session: &str,
    desktop_path: &Path,
    bounds: (f64, f64, f64, f64),
    output_size: (u32, u32),
    context: &str,
) -> image::RgbaImage {
    let desktop = driver.call(
        "get_desktop_state",
        serde_json::json!({
            "session": session,
            "screenshot_out_file": desktop_path,
        }),
    );
    assert!(!desktop.is_error(), "{context}: {}", desktop.raw);
    desktop_window_crop(desktop_path, &desktop, bounds, output_size)
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum MacosPermissionPollOutcome {
    ExpandQuietIndicator(Option<(f64, f64)>),
    PromptVisible { refresh_desktop: bool },
}

fn classify_macos_permission_poll(
    indicator: Option<(f64, f64)>,
    window_changed_pixels: u64,
    minimum_prompt_pixels: u64,
    recaptured_window: bool,
) -> MacosPermissionPollOutcome {
    if window_changed_pixels < minimum_prompt_pixels {
        MacosPermissionPollOutcome::ExpandQuietIndicator(indicator)
    } else {
        MacosPermissionPollOutcome::PromptVisible {
            refresh_desktop: recaptured_window,
        }
    }
}

#[test]
fn macos_permission_poll_refreshes_desktop_when_prompt_appears_after_recapture() {
    assert_eq!(
        classify_macos_permission_poll(Some((140.0, 100.0)), 1263, 1000, true),
        MacosPermissionPollOutcome::PromptVisible {
            refresh_desktop: true,
        }
    );
    assert_eq!(
        classify_macos_permission_poll(None, 1000, 1000, true),
        MacosPermissionPollOutcome::PromptVisible {
            refresh_desktop: true,
        }
    );
    assert_eq!(
        classify_macos_permission_poll(None, 1263, 1000, false),
        MacosPermissionPollOutcome::PromptVisible {
            refresh_desktop: false,
        }
    );
    assert_eq!(
        classify_macos_permission_poll(Some((140.0, 100.0)), 250, 1000, true),
        MacosPermissionPollOutcome::ExpandQuietIndicator(Some((140.0, 100.0)))
    );
    assert_eq!(
        classify_macos_permission_poll(None, 0, 1000, true),
        MacosPermissionPollOutcome::ExpandQuietIndicator(None)
    );
}

fn changed_pixel_count(before: &image::RgbaImage, after: &image::RgbaImage) -> u64 {
    assert_eq!(before.dimensions(), after.dimensions());
    before
        .pixels()
        .zip(after.pixels())
        .filter(|(before, after)| {
            before
                .0
                .iter()
                .zip(after.0.iter())
                .take(3)
                .any(|(before, after)| before.abs_diff(*after) >= 32)
        })
        .count() as u64
}

/// Screen-point centers of the top-chrome buttons that a permission request
/// added or relabelled, read from two `get_window_state` trees of one window.
///
/// Edge 155 adds a "Notifications blocked" button right of the omnibox. Edge
/// 156 turns the left site-information button into an unlabelled chip and
/// shifts the URL text, so a pixel diff of the toolbar is dominated by the
/// text shift rather than the indicator.
fn quiet_permission_indicator_centers(
    before: &serde_json::Value,
    after: &serde_json::Value,
    bounds: (f64, f64, f64, f64),
) -> Vec<(f64, f64)> {
    let chrome_buttons = |tree: &serde_json::Value| -> Vec<(Option<String>, [f64; 4])> {
        tree["elements"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|element| element["role"] == "Button")
            .filter_map(|element| {
                let frame = &element["frame"];
                let rect = [
                    frame["x"].as_f64()?,
                    frame["y"].as_f64()?,
                    frame["w"].as_f64()?,
                    frame["h"].as_f64()?,
                ];
                // Browser permission indicators live in the top chrome.
                (rect[1] + rect[3] <= bounds.1 + bounds.3.min(120.0))
                    .then(|| (element["label"].as_str().map(str::to_owned), rect))
            })
            .collect()
    };
    let unchanged = chrome_buttons(before);
    chrome_buttons(after)
        .into_iter()
        .filter(|button| !unchanged.contains(button))
        .map(|(_, [x, y, w, h])| (x + w / 2.0, y + h / 2.0))
        .collect()
}

/// Toolbar trees from Windows CI recordings before and after
/// `Notification.requestPermission()`: Edge 155 in run 41280330847 and Edge
/// 156 in run 41332120340. Window bounds were (47, 40, 886, 633) in both.
#[test]
fn quiet_permission_indicator_follows_the_changed_toolbar_button() {
    let button = |label: Option<&str>, x: f64, y: f64, w: f64, h: f64| {
        serde_json::json!({
            "role": "Button",
            "label": label,
            "frame": {"x": x, "y": y, "w": w, "h": h},
        })
    };
    let tree = |site_information: serde_json::Value, extra: Option<serde_json::Value>| {
        let mut elements = vec![
            button(Some("Back"), 52.0, 84.0, 32.0, 32.0),
            button(Some("Refresh"), 88.0, 84.0, 32.0, 32.0),
            site_information,
            serde_json::json!({
                "role": "Edit",
                "label": "Address and search bar",
                "frame": {"x": 152.0, "y": 88.0, "w": 509.0, "h": 24.0},
            }),
            button(Some("Favorites"), 725.0, 84.0, 32.0, 32.0),
            serde_json::json!({
                "role": "Document",
                "label": "cua-driver Web Harness",
                "frame": {"x": 52.0, "y": 120.0, "w": 876.0, "h": 548.0},
            }),
        ];
        elements.extend(extra);
        serde_json::json!({ "elements": elements })
    };
    let bounds = (47.0, 40.0, 886.0, 633.0);
    let before = tree(
        button(Some("View site information"), 128.0, 88.0, 24.0, 24.0),
        None,
    );

    let edge_155 = tree(
        button(Some("View site information"), 128.0, 88.0, 24.0, 24.0),
        Some(button(
            Some("Notifications blocked"),
            637.0,
            88.0,
            24.0,
            24.0,
        )),
    );
    assert_eq!(
        quiet_permission_indicator_centers(&before, &edge_155, bounds),
        [(649.0, 100.0)]
    );

    let edge_156 = tree(button(None, 128.0, 88.0, 24.0, 24.0), None);
    assert_eq!(
        quiet_permission_indicator_centers(&before, &edge_156, bounds),
        [(140.0, 100.0)]
    );

    assert!(quiet_permission_indicator_centers(&before, &before, bounds).is_empty());
}

/// Screen-point center of the pixels that changed in the top browser chrome of
/// two captures of the same window. Window captures exclude other processes'
/// windows, so a system notification banner over the toolbar cannot move the
/// result the way it can in a desktop capture.
fn window_chrome_changed_pixel_center(
    before: &image::RgbaImage,
    after: &image::RgbaImage,
    bounds: (f64, f64, f64, f64),
) -> Option<(f64, f64)> {
    assert_eq!(before.dimensions(), after.dimensions());
    let scale_x = f64::from(before.width()) / bounds.2;
    let scale_y = f64::from(before.height()) / bounds.3;
    // Browser permission indicators live in the top chrome, as in
    // `browser_chrome_changed_pixel_center`.
    let bottom = (bounds.3.min(120.0) * scale_y)
        .round()
        .min(f64::from(before.height())) as u32;
    let mut changed = 0_u64;
    let mut x_sum = 0_u64;
    let mut y_sum = 0_u64;
    for y in 0..bottom {
        for x in 0..before.width() {
            let before = before.get_pixel(x, y);
            let after = after.get_pixel(x, y);
            if before
                .0
                .iter()
                .zip(after.0.iter())
                .take(3)
                .any(|(before, after)| before.abs_diff(*after) >= 32)
            {
                changed += 1;
                x_sum += u64::from(x);
                y_sum += u64::from(y);
            }
        }
    }
    (changed > 0).then(|| {
        (
            bounds.0 + (x_sum as f64 / changed as f64) / scale_x,
            bounds.1 + (y_sum as f64 / changed as f64) / scale_y,
        )
    })
}

const MINIMUM_DESKTOP_TO_WINDOW_RATIO: u64 = 2;

fn permission_window_lags_desktop(
    platform: &str,
    window_pixels: u64,
    desktop_pixels: u64,
    minimum_prompt_pixels: u64,
) -> bool {
    desktop_pixels >= minimum_prompt_pixels
        && match platform {
            "linux" => {
                window_pixels.saturating_mul(MINIMUM_DESKTOP_TO_WINDOW_RATIO) < desktop_pixels
            }
            "macos" => window_pixels < minimum_prompt_pixels,
            // On Windows a separate browser surface is expected.
            _ => false,
        }
}

#[test]
fn permission_window_refresh_requires_a_visible_desktop_prompt() {
    // A hosted Helium run caught an unchanged window just before the bubble appeared.
    assert!(permission_window_lags_desktop("macos", 0, 19_529, 1_000));
    assert!(!permission_window_lags_desktop("macos", 0, 999, 1_000));
    assert!(!permission_window_lags_desktop(
        "macos", 1_000, 19_529, 1_000
    ));
    assert!(permission_window_lags_desktop("linux", 1_000, 2_001, 1_000));
    assert!(!permission_window_lags_desktop(
        "linux", 1_000, 2_000, 1_000
    ));
    assert!(!permission_window_lags_desktop("windows", 0, 19_529, 1_000));
}

fn run_browser_owned_permission_prompt(spec: &BrowserSpec) {
    let scenario = format!(
        "{}-{}-standalone-browser-owned-permission",
        std::env::consts::OS,
        spec.name
    );
    let mut spec_case = case(&spec.name, "browser_owned_permission");
    spec_case.oracles = vec![OracleKind::FixtureState, OracleKind::Pixels];
    execute_case(spec_case, |evidence| {
        let mut fixture =
            launch_browser_with_html(spec, &scenario, standalone_browser_permission_prompt_html());
        *evidence = recording_evidence(fixture.driver.recording_dir());
        let (evidence_dir, relative_evidence_dir) = browser_owned_permission_evidence_dir(spec);
        let window_before_path = evidence_dir.join("window-before.png");
        let desktop_before_path = evidence_dir.join("desktop-before.png");
        let window_after_path = evidence_dir.join("window-after.png");
        let desktop_after_path = evidence_dir.join("desktop-after.png");
        let desktop_crop_before_path = evidence_dir.join("desktop-window-crop-before.png");
        let desktop_crop_after_path = evidence_dir.join("desktop-window-crop-after.png");
        let metrics_path = evidence_dir.join("capture-metrics.json");
        let window_session = format!("standalone-browser-permission-window-{}", fixture.pid);
        let after_window_session =
            format!("standalone-browser-permission-window-after-{}", fixture.pid);
        let browser_session = format!("standalone-browser-permission-page-{}", fixture.pid);
        // The window title and the fixture journal can precede the page's first
        // frame. A baseline taken then still shows about:blank, and the page's
        // own paint counts as the permission surface in every later comparison.
        wait_for_observed(&fixture.server, "paint=presented");
        let bounds = browser_window_bounds(&mut fixture.driver, fixture.pid, fixture.window_id);
        let before = fixture.driver.call(
            "get_window_state",
            serde_json::json!({
                "pid": fixture.pid as i64,
                "window_id": fixture.window_id,
                "session": window_session,
                "screenshot_out_file": window_before_path,
            }),
        );
        let assert_window_coverage = |window: &ToolResponse| {
            let chrome = &window.structured()["capture_coverage"]["browser_chrome"];
            if cfg!(target_os = "linux") {
                assert!(
                    chrome.is_null(),
                    "Linux window capture already includes the browser-owned prompt surface: {}",
                    window.raw
                );
            } else {
                let expected = if cfg!(target_os = "macos") {
                    "may_be_incomplete_in_window_scope"
                } else {
                    "not_observable_in_window_scope"
                };
                assert_eq!(chrome["status"], expected, "{}", window.raw);
            }
        };
        assert_window_coverage(&before);
        if !cfg!(target_os = "linux") {
            assert_eq!(
                before.structured()["capture_coverage"]["recovery"]["when"],
                "verified_window_action_ineffective",
                "{}",
                before.raw
            );
            assert_eq!(
                before.structured()["capture_coverage"]["recovery"]["act_target"],
                serde_json::json!({
                    "kind": "desktop",
                    "display_id": "primary",
                }),
                "{}",
                before.raw
            );
            assert!(
                before.structured()["capture_coverage"]["recovery"]
                    .get("escalate")
                    .is_none(),
                "{}",
                before.raw
            );
        }
        let desktop_before = fixture.driver.call(
            "get_desktop_state",
            serde_json::json!({
                "session": window_session,
                "screenshot_out_file": desktop_before_path,
            }),
        );
        assert!(
            !desktop_before.is_error(),
            "desktop baseline capture failed: {}",
            desktop_before.raw
        );
        let (target_id, tab_id) = bind(&mut fixture, &browser_session);
        fixture.driver.start_behavior_recording();
        cdp(
            &mut fixture.driver,
            &browser_session,
            &target_id,
            &tab_id,
            "Runtime.evaluate",
            serde_json::json!({
                "expression": "document.getElementById('standalone-browser-permission').click()",
                "userGesture": true,
            }),
        );
        wait_for_text(
            &fixture.server,
            "standalone-browser-permission-state",
            "permission=requested",
        );
        thread::sleep(Duration::from_millis(250));

        let window_after_args = serde_json::json!({
            "pid": fixture.pid as i64,
            "window_id": fixture.window_id,
            "session": after_window_session,
            "screenshot_out_file": window_after_path,
        });
        let window = fixture
            .driver
            .call("get_window_state", window_after_args.clone());
        assert_window_coverage(&window);
        assert!(
            !window
                .raw
                .to_string()
                .contains("Notification.requestPermission"),
            "window contract leaked fixture prompt internals: {}",
            window.raw
        );
        let desktop = fixture.driver.call(
            "get_desktop_state",
            serde_json::json!({
                "session": window_session,
                "screenshot_out_file": desktop_after_path,
            }),
        );
        assert!(
            !desktop.is_error(),
            "desktop fallback failed: {}",
            desktop.raw
        );

        let window_before = load_capture(&window_before_path);
        let mut window_after = load_capture(&window_after_path);
        assert_eq!(
            window_before.dimensions(),
            window_after.dimensions(),
            "browser window changed size while permission prompt was open"
        );
        let output_size = window_before.dimensions();
        let desktop_crop_before =
            desktop_window_crop(&desktop_before_path, &desktop_before, bounds, output_size);
        let mut desktop_crop_after =
            desktop_window_crop(&desktop_after_path, &desktop, bounds, output_size);
        let compared_pixels = u64::from(output_size.0) * u64::from(output_size.1);
        let minimum_prompt_pixels = (compared_pixels / 1_000).max(1_000);
        let initial_desktop_changed_pixels =
            changed_pixel_count(&desktop_crop_before, &desktop_crop_after);
        let mut quiet_prompt_expanded = false;
        let mut quiet_prompt_indicator = None;

        // Edge can collapse the notification request to a quiet indicator in
        // browser chrome. Expand it, then assess the resulting browser-owned
        // surface with the same pixel oracle.
        // On Windows the prompt is collapsed when the desktop shows no
        // material change or nothing materially beyond the window: Edge 156's
        // collapsed chip shifts the URL text by ~1650 px in both captures. The
        // indicator is the toolbar button the request added or relabelled.
        // macOS locates the indicator in the window capture and gates on its
        // change count: a system notification banner can cover the toolbar in
        // the desktop capture.
        let quiet_indicator = if spec.name != "edge" {
            None
        } else if cfg!(target_os = "windows")
            && (initial_desktop_changed_pixels < minimum_prompt_pixels
                || changed_pixel_count(&window_before, &window_after)
                    .saturating_mul(MINIMUM_DESKTOP_TO_WINDOW_RATIO)
                    >= initial_desktop_changed_pixels)
        {
            let centers = quiet_permission_indicator_centers(
                before.structured(),
                window.structured(),
                bounds,
            );
            assert!(
                centers.len() <= 1,
                "permission request changed more than one browser chrome button: {centers:?}"
            );
            Some(centers.first().copied())
        } else if cfg!(target_os = "macos")
            && changed_pixel_count(&window_before, &window_after) < minimum_prompt_pixels
        {
            // Edge draws the collapsed indicator asynchronously after the
            // page's request resolves, so the first capture can predate it
            // (a hosted run saw no changed chrome pixels 250 ms after the
            // request). Recapture until the chrome changes, or the window
            // changes materially, up to a bounded deadline.
            let deadline = Instant::now() + Duration::from_secs(15);
            let mut indicator =
                window_chrome_changed_pixel_center(&window_before, &window_after, bounds);
            let mut recaptured_window = false;
            while indicator.is_none()
                && changed_pixel_count(&window_before, &window_after) < minimum_prompt_pixels
                && Instant::now() < deadline
            {
                thread::sleep(Duration::from_millis(250));
                let recaptured = fixture.driver.call(
                    "get_window_state",
                    serde_json::json!({
                        "pid": fixture.pid as i64,
                        "window_id": fixture.window_id,
                        "session": after_window_session,
                        "screenshot_out_file": window_after_path,
                    }),
                );
                assert!(
                    !recaptured.is_error(),
                    "recapture while waiting for quiet permission indicator: {}",
                    recaptured.raw
                );
                recaptured_window = true;
                window_after = load_capture(&window_after_path);
                assert_eq!(
                    window_before.dimensions(),
                    window_after.dimensions(),
                    "browser window changed size while waiting for the permission indicator"
                );
                indicator =
                    window_chrome_changed_pixel_center(&window_before, &window_after, bounds);
            }
            match classify_macos_permission_poll(
                indicator,
                changed_pixel_count(&window_before, &window_after),
                minimum_prompt_pixels,
                recaptured_window,
            ) {
                MacosPermissionPollOutcome::ExpandQuietIndicator(indicator) => Some(indicator),
                MacosPermissionPollOutcome::PromptVisible { refresh_desktop } => {
                    if refresh_desktop {
                        // The permission bubble appeared during the window
                        // recapture loop, so refresh desktop-after.png and its
                        // crop to match window-after.png instead of asserting
                        // against the pre-prompt desktop capture.
                        desktop_crop_after = capture_desktop_window_crop(
                            &mut fixture.driver,
                            &window_session,
                            &desktop_after_path,
                            bounds,
                            output_size,
                            "recapture desktop after permission prompt appeared",
                        );
                    }
                    None
                }
            }
        } else {
            None
        };
        if let Some(indicator) = quiet_indicator {
            let (x, y) = indicator.expect(
                "quiet permission indicator did not produce a changed browser chrome region",
            );
            quiet_prompt_indicator = Some((x, y));
            let expanded = fixture.driver.call(
                "click",
                serde_json::json!({
                    "session": window_session,
                    "target": {"kind": "desktop", "display_id": "primary"},
                    "x": x,
                    "y": y,
                }),
            );
            assert!(
                !expanded.is_error(),
                "expand quiet permission indicator: {}",
                expanded.raw
            );
            thread::sleep(Duration::from_millis(250));
            let recaptured_window = fixture.driver.call(
                "get_window_state",
                serde_json::json!({
                    "pid": fixture.pid as i64,
                    "window_id": fixture.window_id,
                    "session": after_window_session,
                    "screenshot_out_file": window_after_path,
                }),
            );
            assert!(
                !recaptured_window.is_error(),
                "recapture expanded quiet permission window: {}",
                recaptured_window.raw
            );
            desktop_crop_after = capture_desktop_window_crop(
                &mut fixture.driver,
                &window_session,
                &desktop_after_path,
                bounds,
                output_size,
                "recapture expanded quiet permission desktop",
            );
            window_after = load_capture(&window_after_path);
            quiet_prompt_expanded = true;
        }

        desktop_crop_before
            .save(&desktop_crop_before_path)
            .expect("write normalized desktop baseline");
        desktop_crop_after
            .save(&desktop_crop_after_path)
            .expect("write normalized desktop permission capture");

        let desktop_changed_pixels = changed_pixel_count(&desktop_crop_before, &desktop_crop_after);
        let mut window_changed_pixels = changed_pixel_count(&window_before, &window_after);
        // A browser can paint the bubble between the window and desktop captures.
        // Once the desktop shows it, sample the same window once more against
        // that fixed desktop. A persistent omission must still fail below.
        if permission_window_lags_desktop(
            std::env::consts::OS,
            window_changed_pixels,
            desktop_changed_pixels,
            minimum_prompt_pixels,
        ) {
            let recaptured = fixture.driver.call("get_window_state", window_after_args);
            assert!(
                !recaptured.is_error(),
                "recapture permission window after desktop: {}",
                recaptured.raw
            );
            assert_window_coverage(&recaptured);
            window_after = load_capture(&window_after_path);
            window_changed_pixels = changed_pixel_count(&window_before, &window_after);
        }
        let desktop_has_materially_more_prompt_pixels = window_changed_pixels
            .saturating_mul(MINIMUM_DESKTOP_TO_WINDOW_RATIO)
            < desktop_changed_pixels;
        let metrics = serde_json::json!({
            "platform": std::env::consts::OS,
            "browser": spec.name,
            "window_bounds": {
                "x": bounds.0,
                "y": bounds.1,
                "width": bounds.2,
                "height": bounds.3,
            },
            "compared_width": output_size.0,
            "compared_height": output_size.1,
            "compared_pixels": compared_pixels,
            "pixel_channel_threshold": 32,
            "minimum_prompt_pixels": minimum_prompt_pixels,
            // Near zero on macOS unless one of the two baselines is stale.
            "baseline_window_to_desktop_changed_pixels":
                changed_pixel_count(&window_before, &desktop_crop_before),
            "initial_desktop_changed_pixels": initial_desktop_changed_pixels,
            "desktop_changed_pixels": desktop_changed_pixels,
            "window_changed_pixels": window_changed_pixels,
            "minimum_desktop_to_window_ratio": MINIMUM_DESKTOP_TO_WINDOW_RATIO,
            "quiet_prompt_expanded": quiet_prompt_expanded,
            "quiet_prompt_indicator": quiet_prompt_indicator.map(|(x, y)| {
                serde_json::json!({"x": x, "y": y})
            }),
            "desktop_has_materially_more_prompt_pixels":
                desktop_has_materially_more_prompt_pixels,
        });
        std::fs::write(
            &metrics_path,
            serde_json::to_vec_pretty(&metrics).expect("serialize capture metrics"),
        )
        .expect("write capture metrics");

        evidence.screenshot = Some(
            relative_evidence_dir
                .join("desktop-after.png")
                .to_string_lossy()
                .replace('\\', "/"),
        );
        evidence.log = Some(
            relative_evidence_dir
                .join("capture-metrics.json")
                .to_string_lossy()
                .replace('\\', "/"),
        );
        assert!(
            desktop_changed_pixels >= minimum_prompt_pixels,
            "desktop capture did not show a material permission surface change: {metrics}"
        );
        if cfg!(target_os = "linux") {
            assert!(
                window_changed_pixels >= minimum_prompt_pixels,
                "Linux window capture omitted the material permission surface change: {metrics}"
            );
            assert!(
                !desktop_has_materially_more_prompt_pixels,
                "Linux desktop capture unexpectedly contained materially more permission UI than window capture: {metrics}"
            );
        } else if cfg!(target_os = "macos") {
            assert!(
                window_changed_pixels >= minimum_prompt_pixels,
                "macOS window capture omitted the tested notification permission surface: {metrics}"
            );
        } else {
            assert!(
                desktop_has_materially_more_prompt_pixels,
                "window capture omitted too little of the permission surface to justify desktop fallback: {metrics}"
            );
        }
        Observation::delivered(
            vec![OracleKind::FixtureState, OracleKind::Pixels],
            Evidence::default(),
        )
    });
}

fn run_cdp_modal(spec: &BrowserSpec) {
    let scenario = format!(
        "{}-{}-standalone-cdp-modal",
        std::env::consts::OS,
        spec.name
    );
    execute_case(foreground_page_case(&spec.name, "cdp_modal"), |evidence| {
        let mut fixture = launch_browser(spec, &scenario);
        *evidence = recording_evidence(fixture.driver.recording_dir());
        let session = format!("standalone-modal-{}", fixture.pid);
        let (target, tab) = bind(&mut fixture, &session);
        fixture.driver.start_behavior_recording();
        for accept in [true, false] {
            let blocked = fixture.driver.call(
                "browser_cdp",
                serde_json::json!({
                    "session":session, "target_id":target, "tab_id":tab,
                    "method":"Runtime.evaluate", "params":{
                        "expression":"window.confirmed = confirm('fixture modal')"
                    }
                }),
            );
            assert_eq!(blocked.structured()["status"], "refused", "{}", blocked.raw);
            let refusal = &blocked.structured()["refusal"];
            assert_eq!(refusal["code"], "browser_action_unavailable");
            assert_eq!(refusal["detail"]["dialog"]["kind"], "confirm");
            assert_eq!(refusal["detail"]["dialog"]["resolvable"], true);
            cdp(
                &mut fixture.driver,
                &session,
                &target,
                &tab,
                "Page.handleJavaScriptDialog",
                serde_json::json!({"accept":accept}),
            );
            assert_eq!(
                evaluate(
                    &mut fixture.driver,
                    &session,
                    &target,
                    &tab,
                    "window.confirmed"
                ),
                accept
            );
        }
        Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
    });
}

/// Page content under every window pixel: a transparent full-viewport button
/// that forwards its click to the fixture's journaled increment counter.
#[cfg(target_os = "linux")]
fn standalone_full_viewport_click_html() -> String {
    standalone_fixture_html().replace(
        "</body>",
        r#"<button id="pixel-cover" aria-label="pixel-cover"
        style="position:fixed;inset:0;width:100vw;height:100vh;z-index:2147483647;opacity:0.01;border:0"
        onclick="document.getElementById('btn-increment').click()">pixel-cover</button>
</body>"#,
    )
}

/// Chromium's X11 renderer drops focus-free synthetic pointer input, but the
/// AT-SPI action of the control under a plain left click still lands (the
/// driver tries it first and refuses only when no control covers the point; a
/// web document's own `doDefault` is never a target). Wayland and the
/// libei/inject lanes have no such route and keep the typed refusal.
#[cfg(target_os = "linux")]
fn linux_x11_background_atspi_click() -> bool {
    std::env::var_os("CUA_INJECT_SOCKET").is_none()
        && cua_driver_testkit::e2e::DisplayServer::current()
            == cua_driver_testkit::e2e::DisplayServer::X11
}

/// The fixture page with every control hidden from the accessibility tree and
/// a transparent layer over it: no control covers any window pixel, so the
/// accessibility hit test resolves only to the page document.
#[cfg(target_os = "linux")]
fn standalone_full_viewport_inert_cover_html() -> String {
    standalone_fixture_html().replace(
        "</body>",
        r#"<style>body > *:not(script):not(style) { visibility: hidden !important; }</style>
</body>"#,
    )
}

/// The fixture page with every other control hidden from the accessibility
/// tree and one button over the lower half of the viewport, where the pixel
/// click lands: the smallest control covering the point is that button, which
/// forwards its click to the fixture's journaled increment counter.
#[cfg(target_os = "linux")]
fn standalone_pixel_target_html() -> String {
    standalone_fixture_html().replace(
        "</body>",
        r#"<style>body > *:not(script):not(style) { visibility: hidden !important; }</style>
<button id="pixel-target" aria-label="pixel-target"
        style="visibility:visible !important;position:fixed;left:0;right:0;top:40%;bottom:0;border:0"
        onclick="document.getElementById('btn-increment').click()">pixel-target</button>
</body>"#,
    )
}

/// Capture id and the click arguments for a background pixel click below the
/// browser toolbar, inside the page.
#[cfg(target_os = "linux")]
fn standalone_pixel_click_args(fixture: &mut BrowserFixture, session: &str) -> serde_json::Value {
    let state = fixture.driver.call(
        "get_window_state",
        serde_json::json!({
            "pid": fixture.pid as i64,
            "window_id": fixture.window_id,
            "session": session,
        }),
    );
    assert!(!state.is_error(), "window capture: {}", state.raw);
    let capture_id = state.structured()["capture_id"]
        .as_str()
        .unwrap_or_else(|| panic!("window capture has no capture_id: {}", state.raw))
        .to_owned();
    let width = state.structured()["screenshot_width"]
        .as_f64()
        .expect("capture width");
    let height = state.structured()["screenshot_height"]
        .as_f64()
        .expect("capture height");
    serde_json::json!({
        "session": session,
        "pid": fixture.pid as i64,
        "window_id": fixture.window_id,
        "x": (width / 2.0).round(),
        "y": (height * 0.65).round(),
        "capture_id": capture_id,
        "delivery_mode": "background",
    })
}

/// X11: a capture-bound background pixel click on a Chromium control is
/// delivered through its AT-SPI action, with no focus, z-order or input leak,
/// and the page sees the click.
#[cfg(target_os = "linux")]
fn run_capture_bound_pixel_click_background_atspi(spec: &BrowserSpec) {
    let scenario = format!(
        "{}-{}-standalone-capture-bound-pixel-click-atspi",
        std::env::consts::OS,
        spec.name
    );
    let case = CaseSpec::delivered(
        format!(
            "{}-{}-standalone-capture-bound-pixel-click-atspi-px-background",
            std::env::consts::OS,
            spec.name
        ),
        spec.name.clone(),
        "standalone-chromium",
        "capture_bound_pixel_click",
        Targeting::Px,
        Delivery::Background,
        Scope::Window,
        DriverRoute::LinuxAtSpiAction,
        vec![
            OracleKind::FixtureState,
            OracleKind::Focus,
            OracleKind::ZOrder,
            OracleKind::NoLeakedInput,
        ],
    );
    execute_case(case, |evidence| {
        let mut fixture = launch_browser_with_html(spec, &scenario, standalone_pixel_target_html());
        *evidence = recording_evidence(fixture.driver.recording_dir());
        wait_for_text(&fixture.server, "lbl-counter", "counter=0");
        let session = format!("standalone-pixel-click-atspi-{}", fixture.pid);
        run_with_background_oracles(&mut fixture, |fixture| {
            let args = standalone_pixel_click_args(fixture, &session);
            let delivered = fixture.driver.call("click", args);
            assert!(
                !delivered.is_error(),
                "background pixel click on a Chromium control was refused: {}",
                delivered.raw
            );
            eprintln!("[standalone-browser] pixel click result: {}", delivered.raw);
            wait_for_text(&fixture.server, "lbl-counter", "counter=1");
            Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
        })
    });
}

/// A capture-bound background pixel click on Chromium page content with no
/// control under the point must not report success without an effect. The
/// structured `background_unavailable` refusal comes before admission, and the
/// refused capture then stays usable for the explicit foreground escalation.
/// `inert` hides every control from the accessibility tree (X11, where a control
/// would be clicked through AT-SPI); otherwise the cover is a button and
/// Wayland and the inject lanes refuse the click outright.
#[cfg(target_os = "linux")]
fn run_capture_bound_pixel_click_refusal(spec: &BrowserSpec, inert: bool) {
    let suffix = if inert { "-inert" } else { "" };
    let scenario = format!(
        "{}-{}-standalone-capture-bound-pixel-click{suffix}",
        std::env::consts::OS,
        spec.name
    );
    let case = CaseSpec::delivered(
        format!(
            "{}-{}-standalone-capture-bound-pixel-click{suffix}-px-background",
            std::env::consts::OS,
            spec.name
        ),
        spec.name.clone(),
        "standalone-chromium",
        "capture_bound_pixel_click",
        Targeting::Px,
        Delivery::Background,
        Scope::Window,
        DriverRoute::Composite,
        vec![
            OracleKind::FixtureState,
            OracleKind::Focus,
            OracleKind::ZOrder,
            OracleKind::NoLeakedInput,
        ],
    )
    .expecting_refusal(vec![RefusalCode::BackgroundUnavailable]);
    execute_case(case, |evidence| {
        let html = if inert {
            standalone_full_viewport_inert_cover_html()
        } else {
            standalone_full_viewport_click_html()
        };
        let mut fixture = launch_browser_with_html(spec, &scenario, html);
        *evidence = recording_evidence(fixture.driver.recording_dir());
        wait_for_text(&fixture.server, "lbl-counter", "counter=0");
        let session = format!("standalone-pixel-click-{}", fixture.pid);
        let mut click_args = None;
        let observation = run_with_background_oracles(&mut fixture, |fixture| {
            let args = standalone_pixel_click_args(fixture, &session);
            let refused = fixture.driver.call("click", args.clone());
            assert!(
                refused.is_error(),
                "background pixel click on Chromium page content reported success \
                 without a refusal: {}",
                refused.raw
            );
            assert_eq!(
                refused.structured()["code"],
                "background_unavailable",
                "{}",
                refused.raw
            );
            assert_eq!(
                refused.structured()["escalation"]["recommended"],
                "foreground",
                "{}",
                refused.raw
            );
            thread::sleep(Duration::from_millis(500));
            wait_for_text(&fixture.server, "lbl-counter", "counter=0");
            click_args = Some(args);
            Observation::refused(
                RefusalCode::BackgroundUnavailable,
                vec![OracleKind::FixtureState],
                refused.text(),
                Evidence::default(),
            )
        });
        let mut foreground = click_args.expect("background click arguments");
        foreground["delivery_mode"] = serde_json::Value::String("foreground".to_owned());
        let landed = fixture.driver.call("click", foreground.clone());
        assert!(
            !landed.is_error(),
            "foreground retry did not reuse the refused capture: {}",
            landed.raw
        );
        if !inert {
            wait_for_text(&fixture.server, "lbl-counter", "counter=1");
        }
        let reused = fixture.driver.call("click", foreground);
        assert!(
            reused.is_error(),
            "a consumed capture was accepted again: {}",
            reused.raw
        );
        observation
    });
}

#[cfg(target_os = "linux")]
fn run_capture_bound_pixel_click_background_refusal(spec: &BrowserSpec) {
    if linux_x11_background_atspi_click() {
        // A control under the point is clicked through AT-SPI on X11; the
        // refusal there is for a point no control covers.
        run_capture_bound_pixel_click_refusal(spec, true);
    } else {
        run_capture_bound_pixel_click_refusal(spec, false);
    }
}

#[cfg(target_os = "linux")]
fn run_capture_bound_pixel_click_background_control(spec: &BrowserSpec) {
    if linux_x11_background_atspi_click() {
        run_capture_bound_pixel_click_background_atspi(spec);
    } else {
        // Wayland and the inject lanes have no AT-SPI pixel route: the row
        // above covers their refusal.
        eprintln!("[standalone-browser] AT-SPI pixel click is X11 only; skipped");
    }
}

fn run_two_window_collision(spec: &BrowserSpec) {
    let scenario = format!(
        "{}-{}-standalone-two-window",
        std::env::consts::OS,
        spec.name
    );
    execute_case(
        refusal_case(
            &spec.name,
            "same_bounds_window_binding",
            RefusalCode::BrowserBindingAmbiguous,
        ),
        |evidence| {
            let mut fixture = launch_browser(spec, &scenario);
            *evidence = recording_evidence(fixture.driver.recording_dir());
            let (second_server, second_pid, second_window_id) =
                launch_additional_window(&mut fixture);
            assert_eq!(second_pid, fixture.pid);
            assert_ne!(second_window_id, fixture.window_id);
            let session = format!("standalone-two-window-{}", fixture.pid);
            run_with_background_oracles(&mut fixture, |fixture| {
                let started = fixture
                    .driver
                    .call("start_session", serde_json::json!({ "session": session }));
                assert!(!started.is_error(), "start_session failed: {}", started.raw);
                let prepared = fixture.driver.call(
                    "browser_prepare",
                    serde_json::json!({
                        "pid": fixture.pid as i64,
                        "window_id": fixture.window_id,
                        "session": session,
                        "strategy": {"kind": "existing_profile"},
                    }),
                );
                assert_eq!(prepared.structured()["status"], "ok", "{}", prepared.raw);
                // Both windows share one title, matching bounds, and a single
                // tab with no visible non-matching tab to prove a different
                // active tab, so both the covered and front windows must refuse.
                let mut last_refused = None;
                for window_id in [fixture.window_id, second_window_id] {
                    let refused = fixture.driver.call(
                        "get_browser_state",
                        serde_json::json!({
                            "pid": fixture.pid as i64,
                            "window_id": window_id,
                            "session": session,
                        }),
                    );
                    assert_eq!(
                        refused.structured()["refusal"]["code"],
                        "browser_binding_ambiguous",
                        "window {window_id} must be refused as ambiguous: {}",
                        refused.raw
                    );
                    last_refused = Some(refused);
                }
                wait_for_text(&fixture.server, "lbl-counter", "counter=0");
                wait_for_text(&second_server, "lbl-counter", "counter=0");
                Observation::refused(
                    RefusalCode::BrowserBindingAmbiguous,
                    vec![OracleKind::FixtureState],
                    last_refused.expect("checked both windows").text(),
                    Evidence::default(),
                )
            })
        },
    );
}

fn settle_between_browser_rows() {
    #[cfg(target_os = "macos")]
    thread::sleep(Duration::from_secs(2));
}

fn run_browser_scenario(run: fn(&BrowserSpec)) {
    let _guard = STANDALONE_BROWSER_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    write_environment_from_env(&EnvironmentRecord::ready(Duration::ZERO))
        .expect("write standalone-browser environment evidence");
    let specs = browser_specs();
    if specs.is_empty() {
        if std::env::var_os("CUA_TEST_REQUIRE_EXTERNAL_BROWSERS").is_some() {
            panic!("no standalone Chrome, Edge, or Chromium executable was found");
        }
        eprintln!("no standalone Chromium browser installed; optional suite skipped");
        return;
    }
    let mut failed_browsers = Vec::new();
    for spec in specs {
        eprintln!(
            "[standalone-browser] {} at {}",
            spec.name,
            spec.executable.display()
        );
        if catch_unwind(AssertUnwindSafe(|| run(&spec))).is_err() {
            failed_browsers.push(spec.name.clone());
        }
        settle_between_browser_rows();
    }
    assert!(
        failed_browsers.is_empty(),
        "standalone browser scenario failed for: {}",
        failed_browsers.join(", ")
    );
}

macro_rules! standalone_browser_test {
    ($name:ident, $run:ident) => {
        #[test]
        #[ignore = "requires an installed standalone Chromium browser and an interactive desktop"]
        fn $name() {
            run_browser_scenario($run);
        }
    };
}

standalone_browser_test!(standalone_browser_roundtrip, run_roundtrip);
standalone_browser_test!(standalone_browser_state_snapshot, run_browser_state);
#[cfg(target_os = "macos")]
standalone_browser_test!(
    standalone_browser_native_omnibox_select_all,
    run_native_omnibox_select_all
);
#[cfg(target_os = "macos")]
standalone_browser_test!(
    standalone_browser_foreground_covered_pixel_click,
    run_foreground_covered_pixel_click
);
#[cfg(target_os = "macos")]
standalone_browser_test!(
    standalone_browser_generic_type_text_completion,
    run_generic_type_text_completion
);
#[cfg(target_os = "macos")]
standalone_browser_test!(
    standalone_browser_web_type_text_verification,
    run_web_type_text_verification
);
#[cfg(target_os = "macos")]
standalone_browser_test!(
    standalone_browser_background_web_click_noop,
    run_background_web_click_noop
);
#[cfg(target_os = "macos")]
standalone_browser_test!(
    standalone_browser_click_moves_typing_off_address_bar,
    run_click_moves_typing_off_address_bar
);
#[cfg(target_os = "macos")]
standalone_browser_test!(
    standalone_browser_background_canvas_pixel_click,
    run_background_canvas_pixel_click
);
#[cfg(target_os = "macos")]
standalone_browser_test!(
    standalone_browser_background_web_popup_pixel_click,
    run_background_web_popup_pixel_click
);
#[cfg(target_os = "macos")]
standalone_browser_test!(
    standalone_browser_background_route_change_click,
    run_background_route_change_click
);
#[cfg(target_os = "macos")]
standalone_browser_test!(
    standalone_browser_background_web_menu_button,
    run_background_web_menu_button
);
standalone_browser_test!(
    standalone_browser_prepare_isolated,
    run_prepare_isolated_launch
);
#[cfg(not(target_os = "macos"))]
standalone_browser_test!(
    standalone_browser_existing_profile_standard_refusal,
    run_existing_profile_standard_refusal
);
standalone_browser_test!(
    standalone_browser_existing_profile,
    run_existing_profile_attach
);
standalone_browser_test!(
    standalone_browser_remote_debugging_off,
    run_remote_debugging_off
);
#[cfg(target_os = "linux")]
standalone_browser_test!(
    standalone_browser_generic_wayland_existing_profile_refusal,
    run_generic_wayland_existing_profile_refusal
);
standalone_browser_test!(standalone_browser_multi_tab, run_multi_tab);
standalone_browser_test!(standalone_browser_same_title_tabs, run_same_title_tabs);
standalone_browser_test!(standalone_browser_cdp_modal, run_cdp_modal);
standalone_browser_test!(
    standalone_browser_owned_permission_prompt,
    run_browser_owned_permission_prompt
);
#[cfg(target_os = "linux")]
standalone_browser_test!(
    standalone_browser_capture_bound_pixel_click_background_refusal,
    run_capture_bound_pixel_click_background_refusal
);
#[cfg(target_os = "linux")]
standalone_browser_test!(
    standalone_browser_capture_bound_pixel_click_background_control,
    run_capture_bound_pixel_click_background_control
);
standalone_browser_test!(
    standalone_browser_window_collision,
    run_two_window_collision
);
