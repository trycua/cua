// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Optional standalone Chrome/Edge browser-tool E2E coverage.
//!
//! These rows use real installed browsers with a fresh driver-owned profile.
//! They are intentionally outside canonical `all`: maintainers dispatch them
//! on interactive desktops where the requested browser is installed.

use std::collections::HashSet;
use std::io::{Read, Write};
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
    FIXTURE_HTML.replace(
        "</body>",
        r#"<a id="standalone-new-tab" data-cua-id="standalone-new-tab" href="/fixture?tab=second" target="_blank" onclick="document.getElementById('standalone-tab-state').textContent='new_tab=open'">Open standalone tab</a>
<span id="standalone-tab-state" data-cua-id="standalone-tab-state">new_tab=closed</span>
<script>
  if (new URLSearchParams(window.location.search).get('tab') === 'second') {
    document.getElementById('standalone-tab-state').textContent = 'new_tab=open';
  }
</script>
</body>"#,
    )
}

/// Synthetic control that records event delivery but deliberately rejects the
/// application action unless the browser marks the click as trusted.
fn standalone_trust_gated_click_html() -> String {
    standalone_fixture_html().replace(
        "</body>",
        r#"<fieldset>
  <legend>trust-gated click</legend>
  <button id="standalone-trust-gated" data-cua-id="standalone-trust-gated">
    Activate trust-gated control
  </button>
  <span id="standalone-trust-gated-state" data-cua-id="standalone-trust-gated-state">
    activation=idle
  </span>
  <div id="standalone-focus-only-host"></div>
  <span id="standalone-focus-only-hint"></span>
</fieldset>
<script>
  // A shadow button whose focus styles its host and the outer document and
  // shows a hint beside it, with nothing on click. Focus is not activation,
  // so none of that may confirm the click.
  const focusOnlyHost = document.getElementById('standalone-focus-only-host');
  const focusOnly = focusOnlyHost.attachShadow({ mode: 'open' });
  focusOnly.innerHTML = '<button aria-label="standalone-shadow-focus-only">Focus only</button>';
  focusOnly.querySelector('button').addEventListener('focus', () => {
    focusOnlyHost.classList.add('focus-within');
    document.body.classList.add('focus-visible');
    Promise.resolve().then(() => {
      document.getElementById('standalone-focus-only-hint').textContent = 'focused';
    });
  });
  const trustGated = document.getElementById('standalone-trust-gated');
  const trustGatedState = document.getElementById('standalone-trust-gated-state');
  // An app that ignores an untrusted click leaves the page alone, so the
  // fixture records that outcome for the harness in a later task. A
  // MessageChannel task is not throttled in a background window.
  const ignored = new MessageChannel();
  ignored.port1.onmessage = () => {
    trustGatedState.textContent = 'activation=ignored-untrusted';
  };
  trustGated.addEventListener('click', event => {
    if (event.isTrusted) {
      trustGatedState.textContent = 'activation=accepted-trusted';
    } else {
      ignored.port2.postMessage(null);
    }
  });
  // A hover change that lands after a long microtask chain belongs to the
  // hover, and must not confirm the ignored click.
  trustGated.addEventListener('mouseenter', () => {
    let chain = Promise.resolve();
    for (let turn = 0; turn < 50; turn++) chain = chain.then(() => null);
    chain.then(() => document.body.appendChild(document.createElement('span')));
  });
</script>
</body>"#,
    )
}

/// The counter button sits under a transparent overlay that swallows clicks,
/// so a trusted event at the button's center lands on the overlay instead.
fn standalone_covered_click_html() -> String {
    standalone_fixture_html().replace(
        "</body>",
        r#"<div id="standalone-click-cover" aria-hidden="true"
        style="position:fixed;inset:0;z-index:2147483647;background:transparent"></div>
</body>"#,
    )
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

fn standalone_reduced_motion_html() -> String {
    standalone_fixture_html().replace(
        "</body>",
        r#"<style>
@keyframes cua-motion-probe {
  from { transform: translateX(0); }
  to { transform: translateX(20px); }
}
#standalone-motion-probe {
  animation: cua-motion-probe 5s linear infinite;
}
@media (prefers-reduced-motion: reduce) {
  #standalone-motion-probe {
    animation-duration: 0.001ms;
    animation-iteration-count: 1;
  }
}
</style>
<span id="standalone-motion-state" data-cua-id="standalone-motion-state">motion=unknown</span>
<div id="standalone-motion-probe" aria-hidden="true">motion probe</div>
<script>
  const motionQuery = matchMedia('(prefers-reduced-motion: reduce)');
  const motionState = document.getElementById('standalone-motion-state');
  const publishMotionState = () => {
    motionState.textContent = motionQuery.matches ? 'motion=reduce' : 'motion=default';
  };
  motionQuery.addEventListener('change', publishMotionState);
  publishMotionState();
</script>
</body>"#,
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

fn standalone_browser_completeness_html() -> String {
    standalone_fixture_html().replace(
        "</body>",
        r#"<fieldset>
  <legend>browser completeness</legend>
  <button id="standalone-alert" data-cua-id="standalone-alert">Open alert</button>
  <button id="standalone-confirm" data-cua-id="standalone-confirm">Open confirm</button>
  <button id="standalone-prompt" data-cua-id="standalone-prompt">Open prompt</button>
  <span id="standalone-dialog-state" data-cua-id="standalone-dialog-state">dialog=none</span>
  <input id="standalone-upload" data-cua-id="standalone-upload" aria-label="standalone-upload" type="file" multiple>
  <span id="standalone-upload-state" data-cua-id="standalone-upload-state">upload=0</span>
  <a id="standalone-download" data-cua-id="standalone-download" aria-label="standalone-download" href="/download" download>Download fixture</a>
  <span id="standalone-hover-state" data-cua-id="standalone-hover-state">hover=false</span>
</fieldset>
<script>
  const dialogState = document.getElementById('standalone-dialog-state');
  document.getElementById('standalone-alert').addEventListener('click', () => {
    setTimeout(() => { alert('fixture alert'); dialogState.textContent = 'dialog=alert:accepted'; }, 0);
  });
  document.getElementById('standalone-confirm').addEventListener('click', () => {
    setTimeout(() => { dialogState.textContent = `dialog=confirm:${confirm('fixture confirm')}`; }, 0);
  });
  document.getElementById('standalone-prompt').addEventListener('click', () => {
    setTimeout(() => { dialogState.textContent = `dialog=prompt:${prompt('fixture prompt', '')}`; }, 0);
  });
  document.getElementById('standalone-upload').addEventListener('change', event => {
    const names = Array.from(event.target.files).map(file => file.name).join(',');
    document.getElementById('standalone-upload-state').textContent = `upload=${event.target.files.length}:${names}`;
  });
  document.getElementById('drag-source').setAttribute('tabindex', '0');
  document.getElementById('drag-source').setAttribute('role', 'button');
  document.getElementById('drag-source').setAttribute('draggable', 'true');
  document.getElementById('drop-target').setAttribute('tabindex', '0');
  document.getElementById('drop-target').setAttribute('role', 'button');
  document.getElementById('click-target').addEventListener('pointerover', () => {
    document.getElementById('standalone-hover-state').textContent = 'hover=true';
  });
  document.getElementById('drop-target').addEventListener('dragover', event => event.preventDefault());
  document.getElementById('drop-target').addEventListener('drop', event => {
    event.preventDefault();
    document.getElementById('drag-status').textContent = 'drag_status=dropped';
  });
</script>
</body>"#,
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
  <legend>browser-owned permission</legend>
  <button id="standalone-browser-permission" data-cua-id="standalone-browser-permission"
          aria-label="Request browser permission">Request browser permission</button>
  <span id="standalone-browser-permission-state"
        data-cua-id="standalone-browser-permission-state"
        style="display:none">permission=idle</span>
</fieldset>
<script>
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

/// A single-line input inside a form. Only a real Enter submits it: the
/// handler records the submitted value, and the keydown mirror records
/// whether the Enter was trusted. A newline typed as text cannot do either.
fn standalone_submit_form_html() -> String {
    standalone_fixture_html().replace(
        "</body>",
        r#"<form id="standalone-submit-form" data-cua-id="standalone-submit-form">
  <input type="text" id="standalone-submit-input" data-cua-id="standalone-submit-input"
         aria-label="standalone-submit-input" autocomplete="off" />
  <button type="submit">Submit standalone form</button>
  <span id="standalone-submit-status" data-cua-id="standalone-submit-status">submits=0</span>
  <span id="standalone-submit-enter" data-cua-id="standalone-submit-enter">enter=none</span>
</form>
<script>
  (() => {
    let submits = 0;
    const input = document.getElementById('standalone-submit-input');
    input.addEventListener('keydown', e => {
      if (e.key === 'Enter') {
        document.getElementById('standalone-submit-enter').textContent =
          `enter=${e.isTrusted ? 'trusted' : 'untrusted'}`;
      }
    });
    document.getElementById('standalone-submit-form').addEventListener('submit', e => {
      e.preventDefault();
      submits += 1;
      document.getElementById('standalone-submit-status').textContent =
        `submits=${submits}:${input.value}`;
    });
  })();
</script>
</body>"#,
    )
}

fn standalone_semantic_fixture_html() -> String {
    let hidden = (0..320)
        .map(|index| {
            format!(
                r#"<button hidden aria-hidden="true" aria-label="Retained control {index}">hidden</button>"#
            )
        })
        .collect::<String>();
    let offscreen = (0..305)
        .map(|index| {
            format!(r#"<button aria-label="Archive item {index}">Archive item {index}</button>"#)
        })
        .collect::<String>();
    standalone_fixture_html()
        .replace("<body>", &format!("<body>{hidden}"))
        .replace(
            "</body>",
            &format!(
                r#"<section aria-label="Retained archive" style="margin-top:2000px">{offscreen}</section></body>"#
            ),
        )
}

fn standalone_frame_fixture_html(oopif_url: &str) -> String {
    let oopif_url = serde_json::to_string(oopif_url).expect("serialize OOPIF fixture URL");
    FIXTURE_HTML.replace(
        "</body>",
        &format!(
            r#"<fieldset>
  <legend>browser frame routes</legend>
  <div id="standalone-shadow-host"></div>
  <span id="standalone-shadow-state" data-cua-id="standalone-shadow-state">shadow=loading</span>
  <iframe id="standalone-same-frame" title="standalone same-process frame"></iframe>
  <span id="standalone-frame-state" data-cua-id="standalone-frame-state">iframe=loading</span>
  <iframe id="standalone-oopif" title="standalone out-of-process frame" src={oopif_url}></iframe>
</fieldset>
<script>
  const shadowState = document.getElementById('standalone-shadow-state');
  const shadow = document.getElementById('standalone-shadow-host').attachShadow({{ mode: 'open' }});
  shadow.innerHTML = `<button id="standalone-shadow-button" aria-label="standalone-shadow-button">Shadow button</button>
    <input id="standalone-shadow-input" aria-label="standalone-shadow-input">`;
  shadow.getElementById('standalone-shadow-button').addEventListener('click', () => {{
    shadowState.textContent = 'shadow=clicked';
  }});
  shadow.getElementById('standalone-shadow-input').addEventListener('input', event => {{
    shadowState.textContent = `shadow=typed:${{event.target.value}}`;
  }});

  const frameState = document.getElementById('standalone-frame-state');
  const sameFrame = document.getElementById('standalone-same-frame');
  sameFrame.addEventListener('load', () => {{ frameState.textContent = 'iframe=ready'; }});
  sameFrame.srcdoc = `<!doctype html><button id="standalone-frame-button" aria-label="standalone-frame-button">Frame button</button>
    <input id="standalone-frame-input" aria-label="standalone-frame-input">
    <script>
      document.getElementById('standalone-frame-button').addEventListener('click', () => {{
        parent.document.getElementById('standalone-frame-state').textContent = 'iframe=clicked';
      }});
      document.getElementById('standalone-frame-input').addEventListener('input', event => {{
        parent.document.getElementById('standalone-frame-state').textContent = 'iframe=typed:' + event.target.value;
      }});
    <\/script>`;
  shadowState.textContent = 'shadow=ready';
</script>
</body>"#
        ),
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
    /// Sessions attached by `prepare_same_space_attachment` before the
    /// background oracles started (macOS only).
    attached_before_observation: Vec<String>,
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
    let mut response = Vec::new();
    if let Err(error) = stream.read_to_end(&mut response) {
        if !matches!(
            error.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ) {
            return Err(format!("read harness CDP endpoint {path}: {error}"));
        }
    }
    let body_start = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| index + 4)
        .ok_or_else(|| format!("CDP endpoint {path} returned no HTTP headers"))?;
    serde_json::from_slice(&response[body_start..])
        .map_err(|error| format!("parse CDP endpoint {path}: {error}"))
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
    harness_cdp_try_call_at_url(ws_url, method, params)
        .unwrap_or_else(|reply| panic!("CDP {method}: {reply}"))
}

/// A harness CDP command whose error reply is returned, not a failure of the test.
fn harness_cdp_try_call_at_url(
    ws_url: &str,
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value, serde_json::Value> {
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
                    return match value.get("error") {
                        Some(_) => Err(value),
                        None => Ok(value["result"].clone()),
                    };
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

// Standalone browser E2E observes host-owned browser profiles and download
// directories that must stay visible to sandboxed browser packages, so these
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
    {
        configure_linux_browser_command(&mut command);
        // Linux existing-profile setup is authorized through the exact
        // Chromium checkbox in AT-SPI. Chromium otherwise commonly exposes
        // only its top-level frame when no screen reader is active.
        command.arg("--force-renderer-accessibility");
    }
    command
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(browser_stderr());
    command
}

#[cfg(target_os = "macos")]
fn configure_macos_test_browser_command(command: &mut Command) {
    // Chromium's own macOS build guidance disables MediaRouter for tests to
    // prevent its unrelated local-network system prompt from covering the
    // browser UI under test. Cua Driver must still fail closed around an
    // unexpected native prompt; this keeps the setup-success row focused on
    // the exact remote-debugging page instead of pre-answering OS consent.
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

fn devtools_active_port(profile: &Path) -> Option<u16> {
    std::fs::read_to_string(profile.join("DevToolsActivePort"))
        .ok()?
        .lines()
        .next()?
        .trim()
        .parse()
        .ok()
}

fn wait_for_devtools_listener_to_close(profile: &Path, port: u16) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let listener_closed = TcpStream::connect_timeout(
            &format!("127.0.0.1:{port}")
                .parse()
                .expect("loopback socket"),
            Duration::from_millis(100),
        )
        .is_err();
        if listener_closed {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "existing-profile DevTools listener {port} remained reachable after end_session; active-port-file={:?}",
            devtools_active_port(profile)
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

fn launch_browser_with_driver(
    spec: &BrowserSpec,
    label: &str,
    html: String,
    mut driver: McpDriver,
) -> BrowserFixture {
    let server = BrowserFixtureServer::start(&html);
    let profile = tempfile::Builder::new()
        .prefix("cua-e2e browser-")
        .tempdir()
        .expect("create isolated browser profile");
    // Helium attachment requires the browser-written exact endpoint file.
    let launch_port = if spec.name == "helium" {
        0
    } else {
        allocate_loopback_port()
    };
    let before = window_ids(&mut driver);
    spawn_browser_command(
        &mut driver,
        spec,
        profile.path(),
        launch_port,
        "about:blank",
        TEST_BROWSER_INITIAL_POSITION,
        BrowserLaunchFlags {
            force_high_device_scale: label.contains("multi-tab"),
            disable_quiet_notification_prompts: label.contains("browser-owned-permission"),
            force_renderer_accessibility: label.contains("background-web-click-noop"),
        },
    );
    let cdp_port = if launch_port == 0 {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(port) = devtools_active_port(profile.path()) {
                break port;
            }
            assert!(
                Instant::now() < deadline,
                "Helium did not publish DevToolsActivePort"
            );
            thread::sleep(Duration::from_millis(50));
        }
    } else {
        launch_port
    };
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
        attached_before_observation: Vec::new(),
    }
}

fn launch_unprepared_browser(spec: &BrowserSpec, label: &str) -> BrowserFixture {
    let mut driver = spawn_driver(label);
    let server = BrowserFixtureServer::start(&standalone_fixture_html());
    let profile = tempfile::Builder::new()
        .prefix("cua-e2e-existing-browser-")
        .tempdir()
        .expect("create existing browser profile");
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
        attached_before_observation: Vec::new(),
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

fn semantic_action_signature(snapshot: &ToolResponse) -> Vec<serde_json::Value> {
    snapshot.structured()["refs"]
        .as_array()
        .expect("semantic refs")
        .iter()
        .map(|entry| {
            serde_json::json!({
                "role": entry["role"],
                "name": entry["name"],
                "actions": entry["actions"],
                "visibility": entry["visibility"],
                "frame": entry["frame"],
            })
        })
        .collect()
}

fn ref_by_label(snapshot: &ToolResponse, fragment: &str) -> String {
    snapshot.structured()["refs"]
        .as_array()
        .and_then(|refs| {
            refs.iter().find(|entry| {
                entry["label"]
                    .as_str()
                    .is_some_and(|label| label.contains(fragment))
            })
        })
        .and_then(|entry| entry["ref"].as_str())
        .unwrap_or_else(|| panic!("missing browser ref {fragment:?}: {}", snapshot.raw))
        .to_owned()
}

fn ref_by_frame_label(snapshot: &ToolResponse, frame: &str, fragment: &str) -> String {
    snapshot.structured()["refs"]
        .as_array()
        .and_then(|refs| {
            refs.iter().find(|entry| {
                entry["frame"] == frame
                    && entry["label"]
                        .as_str()
                        .is_some_and(|label| label.contains(fragment))
            })
        })
        .and_then(|entry| entry["ref"].as_str())
        .unwrap_or_else(|| panic!("missing {frame} browser ref {fragment:?}: {}", snapshot.raw))
        .to_owned()
}

fn semantic_ref_by_name(snapshot: &ToolResponse, name: &str, action: &str) -> String {
    snapshot.structured()["refs"]
        .as_array()
        .and_then(|refs| {
            refs.iter().find(|entry| {
                entry["name"] == name
                    && entry["actions"]
                        .as_array()
                        .is_some_and(|actions| actions.iter().any(|value| value == action))
            })
        })
        .and_then(|entry| entry["ref"].as_str())
        .unwrap_or_else(|| panic!("missing semantic {action} ref {name:?}: {}", snapshot.raw))
        .to_owned()
}

/// On macOS, attaching to an existing Chrome or Edge profile shows Chrome's
/// "Allow remote debugging?" prompt, which brings the browser forward. When
/// the browser shares the user's Space, the driver therefore attaches only
/// while the browser is already in front (or with
/// `delivery_mode:"foreground"`), and refuses a background attachment with
/// `background_unavailable`. Attach here, before the background oracles
/// start, while the test-owned browser is in front. `bind` then checks the
/// refusal under the oracles and reuses this attachment.
fn prepare_same_space_attachment(
    fixture: &mut BrowserFixture,
    session: &str,
) -> Option<ToolResponse> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let started = fixture
        .driver
        .call("start_session", serde_json::json!({ "session": session }));
    assert!(!started.is_error(), "start_session failed: {}", started.raw);
    let raised = fixture.driver.call(
        "bring_to_front",
        serde_json::json!({ "pid": fixture.pid, "window_id": fixture.window_id }),
    );
    assert!(!raised.is_error(), "bring_to_front failed: {}", raised.raw);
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
    fixture.attached_before_observation.push(session.to_owned());
    Some(prepared)
}

/// A background existing-profile attachment while another app is in front
/// on the same Space must refuse without visible effects (macOS).
fn assert_same_space_background_refusal(prepared: &ToolResponse) {
    assert_eq!(
        prepared.structured()["refusal"]["code"],
        "background_unavailable",
        "{}",
        prepared.raw
    );
    assert_eq!(
        prepared.structured()["refusal"]["detail"]["visible_effects"],
        false,
        "{}",
        prepared.raw
    );
    assert_eq!(
        prepared.structured()["refusal"]["detail"]["alternative_delivery_mode"],
        "foreground",
        "{}",
        prepared.raw
    );
}

fn bind(fixture: &mut BrowserFixture, session: &str) -> (String, String, ToolResponse) {
    let attached_before = fixture
        .attached_before_observation
        .iter()
        .any(|attached| attached == session);
    if !attached_before {
        let started = fixture
            .driver
            .call("start_session", serde_json::json!({ "session": session }));
        assert!(!started.is_error(), "start_session failed: {}", started.raw);
    }
    let prepared = fixture.driver.call(
        "browser_prepare",
        serde_json::json!({
            "pid": fixture.pid as i64,
            "window_id": fixture.window_id,
            "session": session,
            "strategy": {"kind": "existing_profile"},
        }),
    );
    if attached_before {
        assert_same_space_background_refusal(&prepared);
    } else {
        assert_eq!(prepared.structured()["status"], "ok", "{}", prepared.raw);
        assert_eq!(
            prepared.structured()["action"],
            "attached_existing_profile",
            "{}",
            prepared.raw
        );
    }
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
    let snapshot = fixture.driver.call(
        "get_browser_state",
        serde_json::json!({
            "target_id": target,
            "tab_id": tab,
            "session": session,
        }),
    );
    assert_eq!(snapshot.structured()["status"], "ok", "{}", snapshot.raw);
    (target, tab, snapshot)
}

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

/// The policy row checks page media state and semantic parity, not desktop
/// posture, so only the fixture oracle applies.
fn reduced_motion_case(browser: &str) -> CaseSpec {
    let action = "browser_reduced_motion_policy";
    CaseSpec::delivered(
        format!("{}-{browser}-standalone-{action}", std::env::consts::OS),
        browser,
        "standalone-chromium",
        action,
        Targeting::Page,
        Delivery::Background,
        Scope::Window,
        DriverRoute::Cdp,
        vec![OracleKind::FixtureState],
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
        prepare_same_space_attachment(&mut fixture, &session);
        run_with_background_oracles(&mut fixture, |fixture| {
            let (target, tab, snapshot) = bind(fixture, &session);
            let click_ref = ref_by_label(&snapshot, "id=btn-increment");
            let click = fixture.driver.call(
                "browser_click",
                serde_json::json!({
                    "target_id": target,
                    "tab_id": tab,
                    "ref": click_ref,
                    "input_route": "dom_event",
                    "session": session,
                }),
            );
            assert_ne!(
                click.action_effect(),
                Some("suspected_noop"),
                "{}",
                click.raw
            );
            assert_eq!(click.action_effect(), Some("confirmed"), "{}", click.raw);
            assert_eq!(
                click.structured()["evidence"][0]["kind"],
                "value_readback",
                "{}",
                click.raw
            );
            wait_for_text(&fixture.server, "lbl-counter", "counter=1");

            let snapshot = fixture.driver.call(
                "get_browser_state",
                serde_json::json!({
                    "target_id": target,
                    "tab_id": tab,
                    "session": session,
                }),
            );
            let input_ref = ref_by_label(&snapshot, "id=txt-input");
            let typed = fixture.driver.call(
                "browser_type",
                serde_json::json!({
                    "target_id": target,
                    "tab_id": tab,
                    "ref": input_ref,
                    "text": "standalone-browser",
                    "session": session,
                }),
            );
            assert_eq!(typed.action_effect(), Some("confirmed"), "{}", typed.raw);
            wait_for_value(&fixture.server, "txt-input", "standalone-browser");

            Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
        })
    });
}

fn run_trust_gated_dom_click(spec: &BrowserSpec) {
    let scenario = format!(
        "{}-{}-standalone-trust-gated-dom-click",
        std::env::consts::OS,
        spec.name
    );
    execute_case(case(&spec.name, "trust_gated_dom_click"), |evidence| {
        let mut fixture =
            launch_browser_with_html(spec, &scenario, standalone_trust_gated_click_html());
        *evidence = recording_evidence(fixture.driver.recording_dir());
        let session = format!("standalone-trust-gated-dom-click-{}", fixture.pid);
        prepare_same_space_attachment(&mut fixture, &session);
        run_with_background_oracles(&mut fixture, |fixture| {
            let (target, tab, snapshot) = bind(fixture, &session);
            let click_ref = ref_by_label(&snapshot, "id=standalone-trust-gated");
            let click = fixture.driver.call(
                "browser_click",
                serde_json::json!({
                    "target_id": target,
                    "tab_id": tab,
                    "ref": click_ref,
                    "input_route": "dom_event",
                    "session": session,
                }),
            );

            assert_eq!(click.action_effect(), Some("unverifiable"), "{}", click.raw);
            assert_eq!(click.action_route(), Some("dom"), "{}", click.raw);
            assert_eq!(
                click.action_delivery_mode(),
                Some("background"),
                "{}",
                click.raw
            );
            assert_eq!(
                click.structured()["escalation"]["target"],
                "page",
                "{}",
                click.raw
            );
            assert_eq!(
                click.structured()["escalation"]["reason"],
                "effect_unconfirmed",
                "{}",
                click.raw
            );
            assert!(
                click.text().contains(
                    "target state remained unchanged; application effect is unverifiable"
                ),
                "{}",
                click.raw
            );
            assert_eq!(click.structured()["evidence"][0]["kind"], "value_readback");
            wait_for_text(
                &fixture.server,
                "standalone-trust-gated-state",
                "activation=ignored-untrusted",
            );

            let focus_only_ref = ref_by_label(&snapshot, "standalone-shadow-focus-only");
            let focus_only = fixture.driver.call(
                "browser_click",
                serde_json::json!({
                    "target_id": target,
                    "tab_id": tab,
                    "ref": focus_only_ref,
                    "input_route": "dom_event",
                    "session": session,
                }),
            );
            assert_eq!(
                focus_only.action_effect(),
                Some("unverifiable"),
                "{}",
                focus_only.raw
            );

            Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
        })
    });
}

fn run_semantic_state(spec: &BrowserSpec) {
    let scenario = format!(
        "{}-{}-standalone-semantic-state",
        std::env::consts::OS,
        spec.name
    );
    execute_case(case(&spec.name, "browser_semantic_state"), |evidence| {
        let mut fixture =
            launch_browser_with_html(spec, &scenario, standalone_semantic_fixture_html());
        *evidence = recording_evidence(fixture.driver.recording_dir());
        let session = format!("standalone-semantic-state-{}", fixture.pid);
        prepare_same_space_attachment(&mut fixture, &session);
        run_with_background_oracles(&mut fixture, |fixture| {
            let (target, tab, _) = bind(fixture, &session);
            let snapshot = fixture.driver.call(
                "get_browser_state",
                serde_json::json!({
                    "target_id": target,
                    "tab_id": tab,
                    "session": session,
                    "snapshot_format": "semantic_v2",
                }),
            );
            assert_eq!(snapshot.structured()["status"], "ok", "{}", snapshot.raw);
            assert_eq!(
                snapshot.structured()["snapshot"]["format"],
                "semantic_v2",
                "{}",
                snapshot.raw
            );
            assert!(
                snapshot.structured()["outline"]
                    .as_str()
                    .is_some_and(|outline| outline.contains("WEB_HARNESS_MARKER_v1")),
                "visible fixture marker missing from semantic outline: {}",
                snapshot.raw
            );
            assert!(
                snapshot.structured()["snapshot"]["omitted"]["css_hidden"]
                    .as_u64()
                    .is_some_and(|count| count >= 320),
                "hidden retained controls were not accounted for: {}",
                snapshot.raw
            );
            assert!(
                snapshot.structured()["snapshot"]["continuation"].is_string(),
                "offscreen fixture state did not produce continuation: {}",
                snapshot.raw
            );
            assert!(
                snapshot.structured()["refs"]
                    .as_array()
                    .is_some_and(|refs| refs.iter().all(|entry| {
                        !entry["name"]
                            .as_str()
                            .unwrap_or_default()
                            .starts_with("Retained control")
                    })),
                "hidden retained action leaked into semantic refs: {}",
                snapshot.raw
            );

            let increment_ref = semantic_ref_by_name(&snapshot, "Increment", "click");
            let clicked = fixture.driver.call(
                "browser_click",
                serde_json::json!({
                    "target_id": target,
                    "tab_id": tab,
                    "ref": increment_ref,
                    "input_route": "dom_event",
                    "session": session,
                }),
            );
            assert_eq!(
                clicked.action_effect(),
                Some("confirmed"),
                "{}",
                clicked.raw
            );
            wait_for_text(&fixture.server, "lbl-counter", "counter=1");

            let refreshed = fixture.driver.call(
                "get_browser_state",
                serde_json::json!({
                    "target_id": target,
                    "tab_id": tab,
                    "session": session,
                    "snapshot_format": "semantic_v2",
                    "query": "txt-input",
                }),
            );
            let input_ref = semantic_ref_by_name(&refreshed, "txt-input", "type");
            let typed = fixture.driver.call(
                "browser_type",
                serde_json::json!({
                    "target_id": target,
                    "tab_id": tab,
                    "ref": input_ref,
                    "text": "semantic-browser",
                    "session": session,
                }),
            );
            assert_eq!(typed.action_effect(), Some("confirmed"), "{}", typed.raw);
            wait_for_value(&fixture.server, "txt-input", "semantic-browser");

            Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
        })
    });
}

fn run_background_type(spec: &BrowserSpec) {
    let scenario = format!(
        "{}-{}-standalone-background-type",
        std::env::consts::OS,
        spec.name
    );
    execute_case(case(&spec.name, "background_type"), |evidence| {
        let mut fixture = launch_browser(spec, &scenario);
        *evidence = recording_evidence(fixture.driver.recording_dir());
        let session = format!("standalone-background-type-{}", fixture.pid);
        prepare_same_space_attachment(&mut fixture, &session);
        run_with_background_oracles(&mut fixture, |fixture| {
            let (target, tab, snapshot) = bind(fixture, &session);
            let input_ref = ref_by_label(&snapshot, "id=txt-input");
            let typed = fixture.driver.call(
                "browser_type",
                serde_json::json!({
                    "target_id": target,
                    "tab_id": tab,
                    "ref": input_ref,
                    "text": "standalone-browser",
                    "session": session,
                }),
            );
            assert_eq!(typed.action_effect(), Some("confirmed"), "{}", typed.raw);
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
                "capture_mode": "ax",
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
                "capture_mode": "ax",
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
            "hotkey",
            serde_json::json!({
                "pid": fixture.pid as i64,
                "window_id": fixture.window_id,
                "x": x,
                "y": y,
                "keys": ["cmd", "a"],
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
fn generic_editor_coordinates(fixture: &mut BrowserFixture) -> (f64, f64) {
    let state = fixture.driver.call(
        "get_window_state",
        serde_json::json!({
            "pid": fixture.pid as i64,
            "window_id": fixture.window_id,
            "capture_mode": "vision",
        }),
    );
    assert!(!state.is_error(), "native browser snapshot: {}", state.raw);
    let index = element_index_containing(state.tree_text(), "generic-long-editor")
        .expect("generic long editor must be present in the native AX tree");
    let elements = state.structured()["elements"]
        .as_array()
        .expect("native snapshot elements");
    let editor_frame = elements
        .iter()
        .find(|element| element["element_index"].as_u64() == Some(index))
        .and_then(|element| element["frame"].as_object())
        .expect("generic long editor frame");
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
            let click_at = |fixture: &mut BrowserFixture, fx: f64, fy: f64| {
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
                assert!(!click.is_error(), "popup click: {}", click.raw);
                click
            };

            let result = click_at(fixture, 1.0 / 6.0, 0.75);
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

            let day = click_at(fixture, 0.5, 0.75);
            assert_eq!(day.action_route(), Some("accessibility"), "{}", day.raw);
            assert_ne!(day.action_effect(), Some("suspected_noop"), "{}", day.raw);
            wait_for_text(&fixture.server, "popup-date-state", "date=15");

            let plain = click_at(fixture, 5.0 / 6.0, 0.75);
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

fn run_trusted_click(spec: &BrowserSpec) {
    let scenario = format!(
        "{}-{}-standalone-trusted-click",
        std::env::consts::OS,
        spec.name
    );
    let case = if cfg!(target_os = "linux") {
        refusal_case(
            &spec.name,
            "trusted_click",
            RefusalCode::BrowserInputTrustUnavailable,
        )
    } else {
        case(&spec.name, "trusted_click")
    };
    execute_case(case, |evidence| {
        let mut fixture = launch_browser(spec, &scenario);
        *evidence = recording_evidence(fixture.driver.recording_dir());
        let session = format!("standalone-trusted-click-{}", fixture.pid);
        prepare_same_space_attachment(&mut fixture, &session);
        run_with_background_oracles(&mut fixture, |fixture| {
            let (target, tab, snapshot) = bind(fixture, &session);
            let click_ref = ref_by_label(&snapshot, "id=btn-increment");
            let click = fixture.driver.call(
                "browser_click",
                serde_json::json!({
                    "target_id": target,
                    "tab_id": tab,
                    "ref": click_ref,
                    "input_route": "trusted",
                    "session": session,
                }),
            );
            if cfg!(target_os = "linux") {
                assert_eq!(click.action_effect(), Some("refused"), "{}", click.raw);
                assert!(
                    click.text().contains("browser_input_trust_unavailable"),
                    "refusal diagnostics must retain the precise code: {}",
                    click.raw
                );
                wait_for_text(&fixture.server, "lbl-counter", "counter=0");
                Observation::refused(
                    RefusalCode::BrowserInputTrustUnavailable,
                    vec![OracleKind::FixtureState],
                    click.text(),
                    Evidence::default(),
                )
            } else {
                assert_eq!(click.action_effect(), Some("unverifiable"), "{}", click.raw);
                wait_for_text(&fixture.server, "lbl-counter", "counter=1");
                Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
            }
        })
    });
}

/// #2882: a trusted ref click whose point another element covers must refuse
/// before dispatch, not report success after clicking the cover. The same ref
/// on the explicit DOM route still reaches the button.
fn run_trusted_click_covered_ref(spec: &BrowserSpec) {
    let scenario = format!(
        "{}-{}-standalone-trusted-click-covered-ref",
        std::env::consts::OS,
        spec.name
    );
    execute_case(
        refusal_case(
            &spec.name,
            "trusted_click_covered_ref",
            RefusalCode::BrowserInputTrustUnavailable,
        ),
        |evidence| {
            let mut fixture =
                launch_browser_with_html(spec, &scenario, standalone_covered_click_html());
            *evidence = recording_evidence(fixture.driver.recording_dir());
            let session = format!("standalone-trusted-click-covered-{}", fixture.pid);
            prepare_same_space_attachment(&mut fixture, &session);
            run_with_background_oracles(&mut fixture, |fixture| {
                let (target, tab, snapshot) = bind(fixture, &session);
                let click_ref = ref_by_label(&snapshot, "id=btn-increment");
                let refused = fixture.driver.call(
                    "browser_click",
                    serde_json::json!({
                        "target_id": target,
                        "tab_id": tab,
                        "ref": click_ref,
                        "input_route": "trusted",
                        "delivery_mode": "foreground",
                        "session": session,
                    }),
                );
                assert_eq!(refused.action_effect(), Some("refused"), "{}", refused.raw);
                assert!(
                    refused.text().contains("browser_input_trust_unavailable"),
                    "{}",
                    refused.raw
                );
                assert!(
                    refused.text().contains("nothing was sent"),
                    "{}",
                    refused.raw
                );
                wait_for_text(&fixture.server, "lbl-counter", "counter=0");

                let synthetic = fixture.driver.call(
                    "browser_click",
                    serde_json::json!({
                        "target_id": target,
                        "tab_id": tab,
                        "ref": click_ref,
                        "input_route": "dom_event",
                        "session": session,
                    }),
                );
                assert_eq!(synthetic.action_route(), Some("dom"), "{}", synthetic.raw);
                wait_for_text(&fixture.server, "lbl-counter", "counter=1");
                Observation::refused(
                    RefusalCode::BrowserInputTrustUnavailable,
                    vec![OracleKind::FixtureState],
                    refused.text(),
                    Evidence::default(),
                )
            })
        },
    );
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
        let navigated = driver.call(
            "browser_navigate",
            serde_json::json!({
                "target_id": target,
                "tab_id": tab,
                "url": target_server.page_url(),
                "session": session,
            }),
        );
        assert_eq!(navigated.structured()["status"], "ok", "{}", navigated.raw);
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
                let snapshot = driver.call(
                    "get_browser_state",
                    serde_json::json!({
                        "target_id": target,
                        "tab_id": tab,
                        "session": session,
                    }),
                );
                let click_ref = ref_by_label(&snapshot, "id=btn-increment");
                let clicked = driver.call(
                    "browser_click",
                    serde_json::json!({
                        "target_id": target,
                        "tab_id": tab,
                        "ref": click_ref,
                        "input_route": "dom_event",
                        "session": session,
                    }),
                );
                assert_eq!(
                    clicked.action_effect(),
                    Some("confirmed"),
                    "{}",
                    clicked.raw
                );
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

fn run_reduced_motion_policy(spec: &BrowserSpec) {
    let scenario = format!(
        "{}-{}-standalone-reduced-motion",
        std::env::consts::OS,
        spec.name
    );
    execute_case(reduced_motion_case(&spec.name), |evidence| {
        let target_server = BrowserFixtureServer::start(&standalone_reduced_motion_html());
        let driver_profiles = driver_profile_root();
        let profiles_before = profile_entries(&driver_profiles);
        let mut driver = spawn_driver(&scenario);
        *evidence = recording_evidence(driver.recording_dir());

        let session = format!("standalone-reduced-motion-{}", spec.name);
        let started = driver.call("start_session", serde_json::json!({ "session": session }));
        assert!(!started.is_error(), "start_session failed: {}", started.raw);

        let prepared = driver.call(
            "browser_prepare",
            serde_json::json!({
                "session": session,
                "allow_launch": true,
                "profile": {"mode": "isolated_new"},
            }),
        );
        assert_eq!(prepared.structured()["status"], "ok", "{}", prepared.raw);
        let prepared_pid = prepared.structured()["prepared_pid"]
            .as_u64()
            .expect("prepared browser pid") as u32;
        let (_window_id, state) =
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

        let navigated = driver.call(
            "browser_navigate",
            serde_json::json!({
                "target_id": target,
                "tab_id": tab,
                "url": target_server.page_url(),
                "session": session,
            }),
        );
        assert_eq!(navigated.structured()["status"], "ok", "{}", navigated.raw);
        wait_for_observed(&target_server, "WEB_HARNESS_MARKER_v1");
        let initial_motion = {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                if let Some(value) = target_server.text("standalone-motion-state") {
                    if matches!(value.as_str(), "motion=default" | "motion=reduce") {
                        break value;
                    }
                }
                assert!(
                    Instant::now() < deadline,
                    "motion fixture did not report baseline state"
                );
                thread::sleep(Duration::from_millis(50));
            }
        };

        let baseline = driver.call(
            "get_browser_state",
            serde_json::json!({
                "target_id": target,
                "tab_id": tab,
                "session": session,
                "snapshot_format": "semantic_v2",
            }),
        );
        assert_eq!(baseline.structured()["status"], "ok", "{}", baseline.raw);
        let baseline_signature = semantic_action_signature(&baseline);

        let reduced = driver.call(
            "browser_motion_policy",
            serde_json::json!({
                "target_id": target,
                "tab_id": tab,
                "mode": "reduce",
                "session": session,
            }),
        );
        assert_eq!(reduced.structured()["status"], "ok", "{}", reduced.raw);
        assert_eq!(reduced.structured()["prefer_reduced_motion"], true);
        assert_eq!(reduced.structured()["css_injected"], false);
        wait_for_text(&target_server, "standalone-motion-state", "motion=reduce");

        let reduced_snapshot = driver.call(
            "get_browser_state",
            serde_json::json!({
                "target_id": target,
                "tab_id": tab,
                "session": session,
                "snapshot_format": "semantic_v2",
            }),
        );
        assert_eq!(
            semantic_action_signature(&reduced_snapshot),
            baseline_signature,
            "reduced-motion policy changed the semantic action surface: {}",
            reduced_snapshot.raw
        );

        let click_ref = semantic_ref_by_name(&reduced_snapshot, "Increment", "click");
        let clicked = driver.call(
            "browser_click",
            serde_json::json!({
                "target_id": target,
                "tab_id": tab,
                "ref": click_ref,
                "input_route": "dom_event",
                "session": session,
            }),
        );
        assert_eq!(
            clicked.action_effect(),
            Some("confirmed"),
            "{}",
            clicked.raw
        );
        wait_for_text(&target_server, "lbl-counter", "counter=1");

        let reset = driver.call(
            "browser_motion_policy",
            serde_json::json!({
                "target_id": target,
                "tab_id": tab,
                "mode": "default",
                "session": session,
            }),
        );
        assert_eq!(reset.structured()["status"], "ok", "{}", reset.raw);
        assert_eq!(reset.structured()["prefer_reduced_motion"], false);
        wait_for_text(&target_server, "standalone-motion-state", &initial_motion);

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

        Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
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
            let attached_before = prepare_same_space_attachment(&mut fixture, &session);
            run_with_background_oracles(&mut fixture, |fixture| {
                if attached_before.is_none() {
                    let started = fixture
                        .driver
                        .call("start_session", serde_json::json!({ "session": session }));
                    assert!(!started.is_error(), "start_session failed: {}", started.raw);
                }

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
                // On macOS the attachment was made before observation, while
                // the browser was in front; check its result, and that a
                // background attachment now refuses without visible effects.
                let prepared = match &attached_before {
                    Some(attached) => {
                        assert_same_space_background_refusal(&prepared);
                        attached
                    }
                    None => &prepared,
                };
                {
                    assert_eq!(prepared.structured()["status"], "ok", "{}", prepared.raw);
                    assert_eq!(
                        prepared.structured()["action"],
                        "attached_existing_profile",
                        "{}",
                        prepared.raw
                    );
                    assert_eq!(
                        prepared.structured()["attachment"]["kind"],
                        "existing_profile"
                    );
                    assert_eq!(
                        prepared.structured()["attachment"]["capabilities_invalidated"],
                        true
                    );
                    assert_eq!(
                        prepared.structured()["attachment"]["next_action"],
                        "get_browser_state"
                    );
                    assert_eq!(
                        prepared.structured()["side_effects"]["launched_browser"],
                        false
                    );
                    assert_eq!(
                        prepared.structured()["side_effects"]["created_profile"],
                        false
                    );
                    assert_eq!(
                        prepared.structured()["side_effects"]["copied_profile_data"],
                        false
                    );

                    let public_result = prepared.raw.to_string();
                    assert!(!public_result.contains("ws://"), "{}", prepared.raw);
                    assert!(
                        !public_result.contains("webSocketDebuggerUrl"),
                        "{}",
                        prepared.raw
                    );
                    assert!(
                        !public_result.contains(&fixture._profile.path().display().to_string()),
                        "{}",
                        prepared.raw
                    );
                }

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
                let snapshot = fixture.driver.call(
                    "get_browser_state",
                    serde_json::json!({
                        "target_id": target,
                        "tab_id": tab,
                        "session": session,
                    }),
                );
                let click_ref = ref_by_label(&snapshot, "id=btn-increment");
                let clicked = fixture.driver.call(
                    "browser_click",
                    serde_json::json!({
                        "target_id": target,
                        "tab_id": tab,
                        "ref": click_ref,
                        "input_route": "dom_event",
                        "session": session,
                    }),
                );
                assert_eq!(
                    clicked.action_effect(),
                    Some("confirmed"),
                    "{}",
                    clicked.raw
                );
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
                    "ending an attachment grant must not close the user-owned browser: {}",
                    windows.raw
                );

                Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
            })
        },
    );
}

/// Helium has no setup descriptor, so an existing-profile attach without an
/// endpoint refuses with `browser_route_unavailable` and no setup side effects.
fn assert_helium_route_refusal(refused: &ToolResponse) {
    assert_eq!(
        refused.structured()["refusal"]["code"],
        "browser_route_unavailable",
        "{}",
        refused.raw
    );
    assert!(
        refused.structured()["refusal"]["detail"]["setup_side_effects"].is_null(),
        "{}",
        refused.raw
    );
}

/// On macOS an existing-profile attach on the user's Space runs only while the
/// browser is in front, so prove the route refusal there before the
/// background oracles start (see `prepare_same_space_attachment`).
fn helium_refusal_in_front(
    fixture: &mut BrowserFixture,
    request: &serde_json::Value,
) -> Option<ToolResponse> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let raised = fixture.driver.call(
        "bring_to_front",
        serde_json::json!({ "pid": fixture.pid, "window_id": fixture.window_id }),
    );
    assert!(!raised.is_error(), "bring_to_front failed: {}", raised.raw);
    let refused = fixture.driver.call("browser_prepare", request.clone());
    assert_helium_route_refusal(&refused);
    Some(refused)
}

/// The background attempt under the oracles. On macOS it meets the same-Space
/// guard and the route refusal proven in front is the observation; elsewhere
/// the background attempt itself is the route refusal.
fn helium_background_refusal(
    fixture: &mut BrowserFixture,
    request: &serde_json::Value,
    foreground_refusal: Option<ToolResponse>,
) -> ToolResponse {
    let refused = fixture.driver.call("browser_prepare", request.clone());
    match foreground_refusal {
        Some(foreground) => {
            assert_same_space_background_refusal(&refused);
            foreground
        }
        None => {
            assert_helium_route_refusal(&refused);
            refused
        }
    }
}

fn run_helium_missing_active_port_refusal(spec: &BrowserSpec) {
    let scenario = format!(
        "{}-helium-standalone-missing-active-port",
        std::env::consts::OS
    );
    execute_case(
        refusal_case(
            &spec.name,
            "browser_prepare_missing_active_port",
            RefusalCode::BrowserRouteUnavailable,
        ),
        |evidence| {
            let mut fixture = launch_browser(spec, &scenario);
            // Keep the real browser-owned listener alive. Only remove the
            // exact endpoint file from this disposable test profile.
            std::fs::rename(
                fixture._profile.path().join("DevToolsActivePort"),
                fixture._profile.path().join("DevToolsActivePort.hidden"),
            )
            .expect("hide fixture endpoint file");
            *evidence = recording_evidence(fixture.driver.recording_dir());
            start_prepare_recording(&mut fixture.driver, spec);
            let session = format!("helium-missing-active-port-{}", fixture.pid);
            let started = fixture
                .driver
                .call("start_session", serde_json::json!({"session": session}));
            assert!(!started.is_error(), "{}", started.raw);
            let request = serde_json::json!({
                "pid": fixture.pid as i64, "window_id": fixture.window_id,
                "session": session, "strategy": {"kind": "existing_profile"}
            });
            let foreground_refusal = helium_refusal_in_front(&mut fixture, &request);
            run_with_background_oracles(&mut fixture, |fixture| {
                let refused = helium_background_refusal(fixture, &request, foreground_refusal);
                wait_for_text(&fixture.server, "lbl-counter", "counter=0");
                Observation::refused(
                    RefusalCode::BrowserRouteUnavailable,
                    vec![OracleKind::FixtureState],
                    refused.text(),
                    Evidence::default(),
                )
            })
        },
    );
}

fn run_helium_setup_refusal(spec: &BrowserSpec) {
    let scenario = format!("{}-helium-standalone-setup-refusal", std::env::consts::OS);
    execute_case(
        refusal_case(
            &spec.name,
            "browser_prepare_existing_profile_setup",
            RefusalCode::BrowserRouteUnavailable,
        ),
        |evidence| {
            let mut fixture = launch_unprepared_browser(spec, &scenario);
            *evidence = recording_evidence(fixture.driver.recording_dir());
            start_prepare_recording(&mut fixture.driver, spec);
            let session = format!("helium-setup-refusal-{}", fixture.pid);
            let started = fixture
                .driver
                .call("start_session", serde_json::json!({"session": session}));
            assert!(!started.is_error(), "{}", started.raw);
            let request = serde_json::json!({
                "pid": fixture.pid as i64, "window_id": fixture.window_id,
                "session": session, "strategy": {"kind": "existing_profile"}
            });
            let foreground_refusal = helium_refusal_in_front(&mut fixture, &request);
            run_with_background_oracles(&mut fixture, |fixture| {
                let refused = helium_background_refusal(fixture, &request, foreground_refusal);
                assert!(devtools_active_port(fixture._profile.path()).is_none());
                let windows = fixture
                    .driver
                    .call("list_windows", serde_json::json!({"pid": fixture.pid}));
                assert!(
                    windows.structured()["windows"]
                        .as_array()
                        .is_some_and(|windows| windows
                            .iter()
                            .any(|window| window["window_id"].as_u64() == Some(fixture.window_id))),
                    "{}",
                    windows.raw
                );
                Observation::refused(
                    RefusalCode::BrowserRouteUnavailable,
                    vec![OracleKind::FixtureState],
                    refused.text(),
                    Evidence::default(),
                )
            })
        },
    );
}

fn run_existing_profile_setup(spec: &BrowserSpec) {
    if spec.name == "helium" {
        run_helium_missing_active_port_refusal(spec);
        return run_helium_setup_refusal(spec);
    }
    let scenario = format!(
        "{}-{}-standalone-existing-profile-setup",
        std::env::consts::OS,
        spec.name
    );
    execute_case(
        case(&spec.name, "browser_prepare_existing_profile_setup"),
        |evidence| {
            let mut fixture = launch_unprepared_browser(spec, &scenario);
            *evidence = recording_evidence(fixture.driver.recording_dir());
            let session = format!("standalone-existing-profile-setup-{}", fixture.pid);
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
                prepared.structured()["side_effects"]["opened_setup_page"],
                true,
                "{}",
                prepared.raw
            );
            assert_eq!(
                prepared.structured()["side_effects"]["closed_setup_page"],
                true,
                "{}",
                prepared.raw
            );
            assert_eq!(
                prepared.structured()["side_effects"]["enabled_remote_debugging"],
                true,
                "{}",
                prepared.raw
            );
            assert!(
                prepared.structured()["side_effects"]["used_bounded_pixel_fallback"].is_boolean(),
                "{}",
                prepared.raw
            );
            assert_eq!(
                prepared.structured()["side_effects"]["launched_browser"],
                false
            );
            assert_eq!(
                prepared.structured()["side_effects"]["created_profile"],
                false
            );
            // The browser writes DevToolsActivePort when its listener comes up,
            // which can trail the setup call's return (slow on Windows runners):
            // poll for it instead of reading the file once.
            let port_deadline = Instant::now() + Duration::from_secs(15);
            let setup_port = loop {
                if let Some(port) = devtools_active_port(fixture._profile.path()) {
                    break port;
                }
                assert!(
                    Instant::now() < port_deadline,
                    "existing-profile setup exposed no DevToolsActivePort in {} within 15 s",
                    fixture._profile.path().display()
                );
                std::thread::sleep(Duration::from_millis(100));
            };

            let public_result = prepared.raw.to_string();
            assert!(!public_result.contains("ws://"), "{}", prepared.raw);
            assert!(
                !public_result.contains(&fixture._profile.path().display().to_string()),
                "{}",
                prepared.raw
            );

            let observation = run_with_background_oracles(&mut fixture, |fixture| {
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
                    .expect("existing-profile setup target")
                    .to_owned();
                let tab = state.structured()["tabs"]
                    .as_array()
                    .and_then(|tabs| tabs.iter().find(|tab| tab["active"] == true))
                    .and_then(|tab| tab["tab_id"].as_str())
                    .expect("existing-profile setup active tab")
                    .to_owned();
                let navigated = fixture.driver.call(
                    "browser_navigate",
                    serde_json::json!({
                        "target_id": target,
                        "tab_id": tab,
                        "url": fixture.server.page_url(),
                        "session": session,
                    }),
                );
                assert_eq!(navigated.structured()["status"], "ok", "{}", navigated.raw);
                wait_for_observed(&fixture.server, "WEB_HARNESS_MARKER_v1");
                let snapshot = fixture.driver.call(
                    "get_browser_state",
                    serde_json::json!({
                        "target_id": target,
                        "tab_id": tab,
                        "session": session,
                    }),
                );
                let click_ref = ref_by_label(&snapshot, "id=btn-increment");
                let clicked = fixture.driver.call(
                    "browser_click",
                    serde_json::json!({
                        "target_id": target,
                        "tab_id": tab,
                        "ref": click_ref,
                        "input_route": "dom_event",
                        "session": session,
                    }),
                );
                assert_eq!(
                    clicked.action_effect(),
                    Some("confirmed"),
                    "{}",
                    clicked.raw
                );
                wait_for_text(&fixture.server, "lbl-counter", "counter=1");
                Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
            });

            // Linux must foreground Chromium briefly to navigate its browser-owned
            // setup surface: Chromium rejects background XSendEvent keystrokes and
            // does not expose an AT-SPI editable-text setter for the omnibox. Keep
            // that bounded native cleanup outside the CDP background-input oracle,
            // then prove its externally visible result exactly on every platform.
            let ended = fixture
                .driver
                .call("end_session", serde_json::json!({ "session": session }));
            assert!(!ended.is_error(), "end_session failed: {}", ended.raw);
            wait_for_devtools_listener_to_close(fixture._profile.path(), setup_port);
            let native = fixture.driver.call(
                "get_window_state",
                serde_json::json!({
                    "pid": fixture.pid as i64,
                    "window_id": fixture.window_id,
                }),
            );
            assert!(
                !native.is_error(),
                "post-cleanup native state failed: {}",
                native.raw
            );
            assert!(
                !native
                    .tree_text()
                    .to_ascii_lowercase()
                    .contains("allow remote debugging"),
                "ending the setup grant left browser-owned consent UI visible: {}",
                native.raw
            );
            let windows = fixture
                .driver
                .call("list_windows", serde_json::json!({"pid": fixture.pid}));
            assert!(
                windows.structured()["windows"]
                    .as_array()
                    .is_some_and(|windows| windows
                        .iter()
                        .any(|window| { window["window_id"].as_u64() == Some(fixture.window_id) })),
                "ending the setup grant must not close the user-owned browser: {}",
                windows.raw
            );
            observation
        },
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
            RefusalCode::BrowserRouteUnavailable,
        ),
        |evidence| {
            let mut driver = spawn_driver(&scenario);
            let server = BrowserFixtureServer::start(&standalone_fixture_html());
            let profile = tempfile::Builder::new()
                .prefix("cua-e2e-generic-wayland-browser-")
                .tempdir()
                .expect("create generic Wayland browser profile");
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
                    assert_eq!(
                        refused.structured()["refusal"]["code"],
                        "browser_route_unavailable",
                        "{}",
                        refused.raw
                    );
                    assert!(
                        refused.structured()["refusal"]["detail"]["setup_side_effects"].is_null(),
                        "generic Wayland must refuse before setup mutation: {}",
                        refused.raw
                    );
                    wait_for_text(&server, "lbl-counter", "counter=0");
                    Observation::refused(
                        RefusalCode::BrowserRouteUnavailable,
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

fn run_stale_ref(spec: &BrowserSpec) {
    let scenario = format!(
        "{}-{}-standalone-stale-ref",
        std::env::consts::OS,
        spec.name
    );
    execute_case(case(&spec.name, "browser_ref_stale"), |evidence| {
        let mut fixture = launch_browser(spec, &scenario);
        *evidence = recording_evidence(fixture.driver.recording_dir());
        let session = format!("standalone-stale-ref-{}", fixture.pid);
        prepare_same_space_attachment(&mut fixture, &session);
        run_with_background_oracles(&mut fixture, |fixture| {
            let (target, tab, first) = bind(fixture, &session);
            let stale_ref = ref_by_label(&first, "id=btn-increment");
            let newer = fixture.driver.call(
                "get_browser_state",
                serde_json::json!({
                    "target_id": target,
                    "tab_id": tab,
                    "session": session,
                }),
            );
            assert_eq!(newer.structured()["status"], "ok", "{}", newer.raw);
            let refused = fixture.driver.call(
                "browser_click",
                serde_json::json!({
                    "target_id": target,
                    "tab_id": tab,
                    "ref": stale_ref,
                    "input_route": "dom_event",
                    "session": session,
                }),
            );
            assert_eq!(refused.action_effect(), Some("refused"), "{}", refused.raw);
            assert!(
                refused.text().contains("browser_ref_stale"),
                "stale-ref refusal diagnostics must retain the precise code: {}",
                refused.raw
            );
            wait_for_text(&fixture.server, "lbl-counter", "counter=0");
            Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
        })
    });
}

fn run_frame_roundtrip(spec: &BrowserSpec) {
    let scenario = format!(
        "{}-{}-standalone-frame-roundtrip",
        std::env::consts::OS,
        spec.name
    );
    let child_server = BrowserFixtureServer::start(FIXTURE_HTML);
    let child_url = child_server.page_url_on_host("localhost");
    execute_case(case(&spec.name, "browser_frame_roundtrip"), |evidence| {
        let html = standalone_frame_fixture_html(&child_url);
        let mut fixture = launch_browser_with_html(spec, &scenario, html);
        *evidence = recording_evidence(fixture.driver.recording_dir());
        wait_for_text(&fixture.server, "standalone-shadow-state", "shadow=ready");
        wait_for_text(&fixture.server, "standalone-frame-state", "iframe=ready");
        wait_for_observed(&child_server, "WEB_HARNESS_MARKER_v1");

        let session = format!("standalone-frame-roundtrip-{}", fixture.pid);
        prepare_same_space_attachment(&mut fixture, &session);
        run_with_background_oracles(&mut fixture, |fixture| {
            let (target, tab, snapshot) = bind(fixture, &session);
            assert_eq!(
                snapshot.structured()["oopif"]["status"],
                "attached",
                "real Chromium did not expose a capability-tested OOPIF: {}",
                snapshot.raw
            );

            let shadow_button = ref_by_frame_label(&snapshot, "main", "standalone-shadow-button");
            let shadow_input = ref_by_frame_label(&snapshot, "main", "standalone-shadow-input");
            let frame_button = ref_by_frame_label(&snapshot, "iframe", "standalone-frame-button");
            let frame_input = ref_by_frame_label(&snapshot, "iframe", "standalone-frame-input");
            let oopif_button = ref_by_frame_label(&snapshot, "oopif", "id=btn-increment");
            let oopif_input = ref_by_frame_label(&snapshot, "oopif", "id=txt-input");

            // The shadow button writes to its host's document and the OOPIF
            // button to its own document, which the click watches. The
            // same-process frame button writes only to the parent document,
            // which the click does not watch.
            for (reference, effect) in [
                (&shadow_button, "confirmed"),
                (&frame_button, "unverifiable"),
                (&oopif_button, "confirmed"),
            ] {
                let clicked = fixture.driver.call(
                    "browser_click",
                    serde_json::json!({
                        "target_id": target,
                        "tab_id": tab,
                        "ref": reference,
                        "input_route": "dom_event",
                        "session": session,
                    }),
                );
                assert_eq!(clicked.action_effect(), Some(effect), "{}", clicked.raw);
            }
            wait_for_text(&fixture.server, "standalone-shadow-state", "shadow=clicked");
            wait_for_text(&fixture.server, "standalone-frame-state", "iframe=clicked");
            wait_for_text(&child_server, "lbl-counter", "counter=1");

            for (reference, text) in [
                (&shadow_input, "shadow-route"),
                (&frame_input, "iframe-route"),
                (&oopif_input, "oopif-route"),
            ] {
                let typed = fixture.driver.call(
                    "browser_type",
                    serde_json::json!({
                        "target_id": target,
                        "tab_id": tab,
                        "ref": reference,
                        "text": text,
                        "session": session,
                    }),
                );
                assert_eq!(typed.action_effect(), Some("confirmed"), "{}", typed.raw);
            }
            wait_for_text(
                &fixture.server,
                "standalone-shadow-state",
                "shadow=typed:shadow-route",
            );
            wait_for_text(
                &fixture.server,
                "standalone-frame-state",
                "iframe=typed:iframe-route",
            );
            wait_for_value(&child_server, "txt-input", "oopif-route");

            Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
        })
    });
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
        let second_html = standalone_fixture_html()
            .replace(
                "<title>cua-driver Web Harness</title>",
                "<title>cua-driver Background Harness</title>",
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
        wait_for_observed(&second_server, "WEB_HARNESS_MARKER_v1");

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
            let navigated = fixture.driver.call(
                "browser_navigate",
                serde_json::json!({
                    "target_id": target,
                    "tab_id": background_tab,
                    "url": navigated_url,
                    "session": session,
                }),
            );
            assert_eq!(navigated.structured()["status"], "ok", "{}", navigated.raw);
            wait_for_observed(&second_server, "WEB_HARNESS_MARKER_v1");

            let snapshot = fixture.driver.call(
                "get_browser_state",
                serde_json::json!({
                    "target_id": target,
                    "tab_id": background_tab,
                    "session": session,
                    "snapshot_format": "semantic_v2",
                    "query": "Increment txt-input",
                    "include_screenshot": true,
                }),
            );
            assert_eq!(snapshot.structured()["status"], "ok", "{}", snapshot.raw);
            assert_eq!(
                snapshot.structured()["screenshot"]["source"],
                "cdp_tab",
                "{}",
                snapshot.raw
            );
            assert!(
                snapshot.structured()["screenshot"]["width"]
                    .as_u64()
                    .is_some_and(|width| width > 0)
                    && snapshot.structured()["screenshot"]["height"]
                        .as_u64()
                        .is_some_and(|height| height > 0),
                "{}",
                snapshot.raw
            );
            assert_eq!(
                snapshot.structured()["screenshot_width"],
                snapshot.structured()["screenshot"]["width"]
            );
            assert_eq!(
                snapshot.structured()["screenshot_height"],
                snapshot.structured()["screenshot"]["height"]
            );
            assert_eq!(snapshot.structured()["screenshot_mime_type"], "image/png");
            assert_eq!(
                snapshot.structured()["screenshot"]["coordinate_space"],
                "viewport_css_px"
            );
            let png_width = snapshot.structured()["screenshot"]["width"]
                .as_f64()
                .expect("PNG width");
            let png_height = snapshot.structured()["screenshot"]["height"]
                .as_f64()
                .expect("PNG height");
            let viewport_width = snapshot.structured()["screenshot"]["viewport_css_width"]
                .as_f64()
                .expect("CSS viewport width");
            let viewport_height = snapshot.structured()["screenshot"]["viewport_css_height"]
                .as_f64()
                .expect("CSS viewport height");
            let pixel_to_css_x = snapshot.structured()["screenshot"]["pixel_to_css_scale_x"]
                .as_f64()
                .expect("screenshot x scale");
            let pixel_to_css_y = snapshot.structured()["screenshot"]["pixel_to_css_scale_y"]
                .as_f64()
                .expect("screenshot y scale");
            assert!(
                viewport_width > 0.0 && viewport_height > 0.0,
                "{}",
                snapshot.raw
            );
            assert!(
                (pixel_to_css_x - viewport_width / png_width).abs() < 1e-9,
                "{}",
                snapshot.raw
            );
            assert!(
                (pixel_to_css_y - viewport_height / png_height).abs() < 1e-9,
                "{}",
                snapshot.raw
            );
            assert!(
                (pixel_to_css_x - 1.0 / device_scale).abs() < 1e-9
                    && (pixel_to_css_y - 1.0 / device_scale).abs() < 1e-9,
                "{}",
                snapshot.raw
            );
            assert!(
                snapshot.raw["result"]["content"]
                    .as_array()
                    .is_some_and(|content| content.iter().any(|item| {
                        item["type"] == "image"
                            && item["mimeType"] == "image/png"
                            && item["data"]
                                .as_str()
                                .is_some_and(|data| data.starts_with("iVBOR"))
                    })),
                "{}",
                snapshot.raw
            );
            let screenshot_data = snapshot.raw["result"]["content"]
                .as_array()
                .and_then(|content| {
                    content
                        .iter()
                        .find(|item| item["type"] == "image")
                        .and_then(|item| item["data"].as_str())
                })
                .expect("inactive-tab PNG data");
            let screenshot_bytes = base64::engine::general_purpose::STANDARD
                .decode(screenshot_data)
                .expect("decode inactive-tab PNG");
            let screenshot = image::load_from_memory(&screenshot_bytes)
                .expect("decode inactive-tab image")
                .to_rgba8();
            let pixel = screenshot.get_pixel(2, 2).0;
            assert!(
                pixel[0].abs_diff(18) <= 2
                    && pixel[1].abs_diff(171) <= 2
                    && pixel[2].abs_diff(52) <= 2,
                "screenshot did not come from the green inactive tab: rgba={pixel:?}"
            );
            let click_ref = semantic_ref_by_name(&snapshot, "Increment", "click");
            let trusted = fixture.driver.call(
                "browser_click",
                serde_json::json!({
                    "target_id": target,
                    "tab_id": background_tab,
                    "ref": click_ref,
                    "session": session,
                }),
            );
            let trusted_clicks = if !cfg!(target_os = "linux") {
                assert_eq!(
                    trusted.action_effect(),
                    Some("unverifiable"),
                    "{}",
                    trusted.raw
                );
                1
            } else {
                assert_eq!(trusted.action_effect(), Some("refused"), "{}", trusted.raw);
                assert!(
                    trusted.text().contains("browser_input_trust_unavailable"),
                    "{}",
                    trusted.raw
                );
                0
            };
            wait_for_text(
                &second_server,
                "lbl-counter",
                &format!("counter={trusted_clicks}"),
            );

            let snapshot = fixture.driver.call(
                "get_browser_state",
                serde_json::json!({
                    "target_id": target,
                    "tab_id": background_tab,
                    "session": session,
                    "snapshot_format": "semantic_v2",
                    "query": "Increment",
                }),
            );
            let click_ref = semantic_ref_by_name(&snapshot, "Increment", "click");
            let clicked = fixture.driver.call(
                "browser_click",
                serde_json::json!({
                    "target_id": target,
                    "tab_id": background_tab,
                    "ref": click_ref,
                    "input_route": "dom_event",
                    "session": session,
                }),
            );
            assert_eq!(
                clicked.action_effect(),
                Some("confirmed"),
                "{}",
                clicked.raw
            );

            let snapshot = fixture.driver.call(
                "get_browser_state",
                serde_json::json!({
                    "target_id": target,
                    "tab_id": background_tab,
                    "session": session,
                    "snapshot_format": "semantic_v2",
                    "query": "txt-input",
                }),
            );
            let input_ref = semantic_ref_by_name(&snapshot, "txt-input", "type");
            let typed = fixture.driver.call(
                "browser_type",
                serde_json::json!({
                    "target_id": target,
                    "tab_id": background_tab,
                    "ref": input_ref,
                    "text": "inactive-tab",
                    "session": session,
                }),
            );
            assert_eq!(typed.action_effect(), Some("confirmed"), "{}", typed.raw);

            let snapshot = fixture.driver.call(
                "get_browser_state",
                serde_json::json!({
                    "target_id": target,
                    "tab_id": background_tab,
                    "session": session,
                    "snapshot_format": "semantic_v2",
                    "query": "txt-input",
                }),
            );
            let input_ref = semantic_ref_by_name(&snapshot, "txt-input", "type");
            let keyed = fixture.driver.call(
                "browser_type",
                serde_json::json!({
                    "target_id": target,
                    "tab_id": background_tab,
                    "ref": input_ref,
                    "text": "keys",
                    "mode": "keystrokes",
                    "session": session,
                }),
            );
            assert_eq!(keyed.action_effect(), Some("confirmed"), "{}", keyed.raw);

            wait_for_text(
                &second_server,
                "lbl-counter",
                &format!("counter={}", trusted_clicks + 1),
            );
            wait_for_value(&second_server, "txt-input", "inactive-tabkeys");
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
    execute_case(
        case(&spec.name, "same_title_tab_selection_unknown"),
        |evidence| {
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
                    if state.structured()["tabs"]
                        .as_array()
                        .is_some_and(|tabs| tabs.len() >= 2)
                    {
                        break state;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "same-title bind failed: {}",
                        state.raw
                    );
                    thread::sleep(Duration::from_millis(100));
                };
                assert_eq!(rebound.structured()["binding_quality"], "exact");
                let tabs = rebound.structured()["tabs"]
                    .as_array()
                    .expect("same-title tab list");
                assert!(tabs
                    .iter()
                    .any(|tab| tab["url"] == fixture.server.page_url()));
                assert!(tabs
                    .iter()
                    .any(|tab| tab["url"] == second_server.page_url()));
                // The title cannot tell the two apart. Where the browser's tab strip says
                // which tab of this window is selected (exactly one of its tabs marked
                // `tabActive: true`), the one brought to the front is named and its sibling
                // is not; where it does not, selection stays unknown, never guessed.
                // A tab of another window can close between the listing and its lookup.
                let window_of = |target: &str| {
                    harness_cdp_try_call_at_url(
                        &browser_endpoint_url(fixture.cdp_port),
                        "Browser.getWindowForTarget",
                        serde_json::json!({ "targetId": target }),
                    )
                    .ok()?["windowId"]
                        .as_i64()
                };
                let pages =
                    harness_cdp_call(fixture.cdp_port, "Target.getTargets", serde_json::json!({}));
                let front_window = pages["targetInfos"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|target| {
                        target["type"] == "page" && target["url"] == fixture.server.page_url()
                    })
                    .and_then(|target| target["targetId"].as_str())
                    .and_then(window_of);
                let strip = harness_cdp_call(
                    fixture.cdp_port,
                    "Target.getTargets",
                    serde_json::json!({ "filter": [{ "type": "tab" }] }),
                );
                let selected_in_window = strip["targetInfos"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|tab| {
                        tab.pointer("/embedderData/tabActive") == Some(&serde_json::json!(true))
                    })
                    .filter_map(|tab| tab["targetId"].as_str())
                    .filter(|tab| front_window.is_some() && window_of(tab) == front_window)
                    .count();
                let strip_says = selected_in_window == 1;
                let active = |url: &str| {
                    tabs.iter()
                        .find(|tab| tab["url"] == url)
                        .map(|tab| tab["active"].clone())
                        .expect("tab listed")
                };
                let named = (
                    active(fixture.server.page_url()),
                    active(second_server.page_url()),
                );
                let expected = if strip_says {
                    (serde_json::json!(true), serde_json::json!(false))
                } else {
                    (serde_json::Value::Null, serde_json::Value::Null)
                };
                assert_eq!(
                    named, expected,
                    "same-title selection must come from the tab strip, or be unknown (tab strip said: {strip_says}): {}",
                    rebound.raw
                );
                Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
            })
        },
    );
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
        if cfg!(target_os = "linux") {
            assert!(
                before.structured()["capture_coverage"]["browser_chrome"].is_null(),
                "Linux window capture already includes the browser-owned prompt surface: {}",
                before.raw
            );
        } else if cfg!(target_os = "macos") {
            assert_eq!(
                before.structured()["capture_coverage"]["browser_chrome"]["status"],
                "may_be_incomplete_in_window_scope",
                "{}",
                before.raw
            );
        } else {
            assert_eq!(
                before.structured()["capture_coverage"]["browser_chrome"]["status"],
                "not_observable_in_window_scope",
                "{}",
                before.raw
            );
        }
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
        let (target_id, tab_id, snapshot) = bind(&mut fixture, &browser_session);
        fixture.driver.start_behavior_recording();
        // Windows can prove and deliver a native trusted pointer route for
        // both Chrome and Edge. Edge rejects a synthetic DOM click before it
        // opens browser chrome. Linux/macOS currently expose only dom_event
        // through browser_click; Linux Chrome accepts it for this API.
        let input_route = if cfg!(target_os = "windows") {
            "trusted"
        } else {
            "dom_event"
        };
        let clicked = fixture.driver.call(
            "browser_click",
            serde_json::json!({
                "target_id": target_id,
                "tab_id": tab_id,
                "ref": ref_by_label(&snapshot, "id=standalone-browser-permission"),
                "input_route": input_route,
                "session": browser_session,
            }),
        );
        assert!(
            !clicked.is_error(),
            "permission trigger failed: {}",
            clicked.raw
        );
        wait_for_text(
            &fixture.server,
            "standalone-browser-permission-state",
            "permission=requested",
        );
        thread::sleep(Duration::from_millis(250));

        let window = fixture.driver.call(
            "get_window_state",
            serde_json::json!({
                "pid": fixture.pid as i64,
                "window_id": fixture.window_id,
                "session": after_window_session,
                "screenshot_out_file": window_after_path,
            }),
        );
        if cfg!(target_os = "linux") {
            assert!(
                window.structured()["capture_coverage"]["browser_chrome"].is_null(),
                "Linux window capture already includes the browser-owned prompt surface: {}",
                window.raw
            );
        } else if cfg!(target_os = "macos") {
            assert_eq!(
                window.structured()["capture_coverage"]["browser_chrome"]["status"],
                "may_be_incomplete_in_window_scope",
                "{}",
                window.raw
            );
        } else {
            assert_eq!(
                window.structured()["capture_coverage"]["browser_chrome"]["status"],
                "not_observable_in_window_scope",
                "{}",
                window.raw
            );
        }
        assert!(
            !window
                .raw
                .to_string()
                .contains("Notification.requestPermission"),
            "window contract leaked fixture prompt internals: {}",
            window.raw
        );
        let mut desktop = fixture.driver.call(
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
        let minimum_desktop_to_window_ratio = 2_u64;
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
                    .saturating_mul(minimum_desktop_to_window_ratio)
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
                window_after = load_capture(&window_after_path);
                assert_eq!(
                    window_before.dimensions(),
                    window_after.dimensions(),
                    "browser window changed size while waiting for the permission indicator"
                );
                indicator =
                    window_chrome_changed_pixel_center(&window_before, &window_after, bounds);
            }
            if changed_pixel_count(&window_before, &window_after) < minimum_prompt_pixels {
                Some(indicator)
            } else {
                None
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
            desktop = fixture.driver.call(
                "get_desktop_state",
                serde_json::json!({
                    "session": window_session,
                    "screenshot_out_file": desktop_after_path,
                }),
            );
            assert!(
                !desktop.is_error(),
                "recapture expanded quiet permission desktop: {}",
                desktop.raw
            );
            window_after = load_capture(&window_after_path);
            desktop_crop_after =
                desktop_window_crop(&desktop_after_path, &desktop, bounds, output_size);
            quiet_prompt_expanded = true;
        }

        desktop_crop_before
            .save(&desktop_crop_before_path)
            .expect("write normalized desktop baseline");
        desktop_crop_after
            .save(&desktop_crop_after_path)
            .expect("write normalized desktop permission capture");

        let desktop_changed_pixels = changed_pixel_count(&desktop_crop_before, &desktop_crop_after);
        let window_changed_pixels = changed_pixel_count(&window_before, &window_after);
        let desktop_has_materially_more_prompt_pixels = window_changed_pixels
            .saturating_mul(minimum_desktop_to_window_ratio)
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
            "initial_desktop_changed_pixels": initial_desktop_changed_pixels,
            "desktop_changed_pixels": desktop_changed_pixels,
            "window_changed_pixels": window_changed_pixels,
            "minimum_desktop_to_window_ratio": minimum_desktop_to_window_ratio,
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

fn run_dialogs(spec: &BrowserSpec) {
    let scenario = format!("{}-{}-standalone-dialogs", std::env::consts::OS, spec.name);
    let spec_case = if cfg!(target_os = "linux") {
        foreground_page_case(&spec.name, "browser_dialogs")
    } else {
        case(&spec.name, "browser_dialogs")
    };
    execute_case(spec_case, |evidence| {
        let mut fixture =
            launch_browser_with_html(spec, &scenario, standalone_browser_completeness_html());
        *evidence = recording_evidence(fixture.driver.recording_dir());
        let session = format!("standalone-dialogs-{}", fixture.pid);
        let (target_id, tab_id, snapshot) = bind(&mut fixture, &session);
        let primed = fixture.driver.call(
            "browser_dialog",
            serde_json::json!({
                "target_id": target_id,
                "tab_id": tab_id,
                "action": "inspect",
                "session": session,
            }),
        );
        assert_eq!(primed.structured()["present"], false, "{}", primed.raw);

        let sentinel = if cfg!(target_os = "linux") {
            None
        } else {
            Some(ForegroundSentinel::launch(&mut fixture.driver))
        };
        let target = TargetWindow {
            pid: fixture.pid,
            native_id: fixture.window_id,
        };
        fixture.driver.start_behavior_recording();
        let mut passed_oracles = vec![OracleKind::FixtureState];

        for (button, kind, action, prompt_text, expected) in [
            (
                "id=standalone-alert",
                "alert",
                "accept",
                None,
                "dialog=alert:accepted",
            ),
            (
                "id=standalone-confirm",
                "confirm",
                "dismiss",
                None,
                "dialog=confirm:false",
            ),
            (
                "id=standalone-prompt",
                "prompt",
                "accept",
                Some("fixture response"),
                "dialog=prompt:fixture response",
            ),
        ] {
            // Opening a native browser modal can activate Chromium. Treat that
            // as fixture setup, then prove the typed inspect/resolve operation
            // itself preserves a fully occluded background posture.
            let clicked = fixture.driver.call(
                "browser_click",
                serde_json::json!({
                    "target_id": target_id,
                    "tab_id": tab_id,
                    "ref": ref_by_label(&snapshot, button),
                    "input_route": "dom_event",
                    "session": session,
                }),
            );
            assert_eq!(
                clicked.action_effect(),
                Some("unverifiable"),
                "{}",
                clicked.raw
            );
            thread::sleep(Duration::from_millis(100));

            if cfg!(target_os = "linux") {
                let deadline = Instant::now() + Duration::from_secs(5);
                let current = loop {
                    let current = fixture.driver.call(
                        "browser_dialog",
                        serde_json::json!({
                            "target_id": target_id,
                            "tab_id": tab_id,
                            "action": "inspect",
                            "session": session,
                        }),
                    );
                    if current.structured()["present"] == true {
                        break current;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "{kind} dialog was not observed: {}",
                        current.raw
                    );
                    thread::sleep(Duration::from_millis(25));
                };
                assert_eq!(current.structured()["kind"], kind, "{}", current.raw);
                let dialog_id = current.structured()["dialog_id"]
                    .as_str()
                    .expect("opaque dialog id")
                    .to_owned();
                let mut args = serde_json::json!({
                    "target_id": target_id,
                    "tab_id": tab_id,
                    "action": action,
                    "dialog_id": dialog_id,
                    "delivery_mode": "foreground",
                    "session": session,
                });
                if let Some(prompt_text) = prompt_text {
                    args["prompt_text"] = serde_json::Value::String(prompt_text.to_owned());
                }
                let handled = fixture.driver.call("browser_dialog", args);
                assert_eq!(handled.structured()["status"], "ok", "{}", handled.raw);
                wait_for_text(&fixture.server, "standalone-dialog-state", expected);
                continue;
            }

            sentinel
                .as_ref()
                .expect("background dialog sentinel")
                .prepare_background_observation(&mut fixture.driver, target)
                .expect("occlude the open JavaScript dialog");

            let (_, passed) = sentinel
                .as_ref()
                .expect("background dialog sentinel")
                .observe_background(target, || {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    let current = loop {
                        let current = fixture.driver.call(
                            "browser_dialog",
                            serde_json::json!({
                                "target_id": target_id,
                                "tab_id": tab_id,
                                "action": "inspect",
                                "session": session,
                            }),
                        );
                        if current.structured()["present"] == true {
                            break current;
                        }
                        assert!(
                            Instant::now() < deadline,
                            "{kind} dialog was not observed: {}",
                            current.raw
                        );
                        thread::sleep(Duration::from_millis(25));
                    };
                    assert_eq!(current.structured()["kind"], kind, "{}", current.raw);
                    let dialog_id = current.structured()["dialog_id"]
                        .as_str()
                        .expect("opaque dialog id")
                        .to_owned();
                    let mut args = serde_json::json!({
                        "target_id": target_id,
                        "tab_id": tab_id,
                        "action": action,
                        "dialog_id": dialog_id,
                        "session": session,
                    });
                    if let Some(prompt_text) = prompt_text {
                        args["prompt_text"] = serde_json::Value::String(prompt_text.to_owned());
                    }
                    let handled = fixture.driver.call("browser_dialog", args);
                    assert_eq!(handled.structured()["status"], "ok", "{}", handled.raw);
                    wait_for_text(&fixture.server, "standalone-dialog-state", expected);
                    Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
                })
                .expect("observe background JavaScript dialog resolution");
            passed_oracles.extend(passed);
        }

        Observation::delivered(passed_oracles, Evidence::default())
    });
}

#[cfg(target_os = "linux")]
fn run_dialog_background_refusal(spec: &BrowserSpec) {
    let scenario = format!(
        "{}-{}-standalone-dialog-background-refusal",
        std::env::consts::OS,
        spec.name
    );
    execute_case(
        refusal_case(
            &spec.name,
            "browser_dialogs_background",
            RefusalCode::BrowserInputTrustUnavailable,
        ),
        |evidence| {
            let mut fixture =
                launch_browser_with_html(spec, &scenario, standalone_browser_completeness_html());
            *evidence = recording_evidence(fixture.driver.recording_dir());
            let session = format!("standalone-dialog-refusal-{}", fixture.pid);
            prepare_same_space_attachment(&mut fixture, &session);
            run_with_background_oracles(&mut fixture, |fixture| {
                let (target_id, tab_id, _) = bind(fixture, &session);
                let refused = fixture.driver.call(
                    "browser_dialog",
                    serde_json::json!({
                        "target_id": target_id,
                        "tab_id": tab_id,
                        "action": "accept",
                        "dialog_id": "dialog-unavailable",
                        "session": session,
                    }),
                );
                assert_eq!(refused.structured()["status"], "refused", "{}", refused.raw);
                assert_eq!(
                    refused.structured()["refusal"]["code"],
                    "browser_input_trust_unavailable",
                    "{}",
                    refused.raw
                );
                wait_for_text(&fixture.server, "standalone-dialog-state", "dialog=none");
                Observation::refused(
                    RefusalCode::BrowserInputTrustUnavailable,
                    vec![OracleKind::FixtureState],
                    refused.text(),
                    Evidence::default(),
                )
            })
        },
    );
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

fn run_upload(spec: &BrowserSpec) {
    let scenario = format!("{}-{}-standalone-upload", std::env::consts::OS, spec.name);
    execute_case(case(&spec.name, "browser_file_upload"), |evidence| {
        let mut fixture =
            launch_browser_with_html(spec, &scenario, standalone_browser_completeness_html());
        *evidence = recording_evidence(fixture.driver.recording_dir());
        let session = format!("standalone-upload-{}", fixture.pid);
        prepare_same_space_attachment(&mut fixture, &session);
        run_with_background_oracles(&mut fixture, |fixture| {
            let (target, tab, _) = bind(fixture, &session);
            let snapshot = fixture.driver.call(
                "get_browser_state",
                serde_json::json!({
                    "target_id": target,
                    "tab_id": tab,
                    "session": session,
                    "snapshot_format": "semantic_v2",
                    "query": "standalone-upload",
                }),
            );
            let upload_ref = semantic_ref_by_name(&snapshot, "standalone-upload", "upload");
            let directory = tempfile::tempdir().expect("create upload fixture directory");
            let path = directory.path().join("fixture-upload.txt");
            std::fs::write(&path, b"fixture upload payload").expect("write upload fixture");
            let canonical = std::fs::canonicalize(&path).expect("canonical upload fixture");
            let uploaded = fixture.driver.call(
                "browser_set_input_files",
                serde_json::json!({
                    "target_id": target,
                    "tab_id": tab,
                    "ref": upload_ref,
                    "files": [canonical],
                    "session": session,
                }),
            );
            assert_eq!(uploaded.structured()["status"], "ok", "{}", uploaded.raw);
            assert_eq!(uploaded.structured()["file_count"], 1, "{}", uploaded.raw);
            let public = uploaded.raw.to_string();
            assert!(
                !public.contains(&path.display().to_string()),
                "{}",
                uploaded.raw
            );
            assert!(!public.contains("fixture-upload.txt"), "{}", uploaded.raw);
            wait_for_text(
                &fixture.server,
                "standalone-upload-state",
                "upload=1:fixture-upload.txt",
            );
            Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
        })
    });
}

fn run_pointer_actions(spec: &BrowserSpec) {
    let scenario = format!("{}-{}-standalone-pointer", std::env::consts::OS, spec.name);
    execute_case(case(&spec.name, "browser_pointer_actions"), |evidence| {
        let html = standalone_browser_completeness_html().replace(
            "</head>",
            "<style>#scroll-tall { scroll-behavior: smooth; }</style></head>",
        );
        let mut fixture = launch_browser_with_html(spec, &scenario, html);
        *evidence = recording_evidence(fixture.driver.recording_dir());
        let session = format!("standalone-pointer-{}", fixture.pid);
        prepare_same_space_attachment(&mut fixture, &session);
        run_with_background_oracles(&mut fixture, |fixture| {
            let (target, tab, _) = bind(fixture, &session);
            let snapshot = fixture.driver.call(
                "get_browser_state",
                serde_json::json!({
                    "target_id": target,
                    "tab_id": tab,
                    "session": session,
                    "snapshot_format": "semantic_v2",
                }),
            );
            assert_eq!(snapshot.structured()["status"], "ok", "{}", snapshot.raw);

            let content_ref = snapshot.structured()["content_refs"]
                .as_array()
                .and_then(|refs| refs.first())
                .and_then(|entry| entry["ref"].as_str())
                .expect("semantic snapshot content ref");
            let refused = fixture.driver.call(
                "browser_pointer",
                serde_json::json!({
                    "target_id": target,
                    "tab_id": tab,
                    "ref": content_ref,
                    "action": "hover",
                    "input_route": "dom_event",
                    "session": session,
                }),
            );
            assert_eq!(refused.action_effect(), Some("refused"), "{}", refused.raw);
            assert!(
                refused.text().contains("browser_action_unavailable"),
                "{}",
                refused.raw
            );

            let click_ref = semantic_ref_by_name(&snapshot, "border-click-target", "pointer");

            for action in ["hover", "right_click", "double_click"] {
                let response = fixture.driver.call(
                    "browser_pointer",
                    serde_json::json!({
                        "target_id": target,
                        "tab_id": tab,
                        "ref": click_ref,
                        "action": action,
                        "input_route": "dom_event",
                        "session": session,
                    }),
                );
                assert_eq!(
                    response.action_effect(),
                    Some("unverifiable"),
                    "{}",
                    response.raw
                );
            }
            wait_for_text(&fixture.server, "standalone-hover-state", "hover=true");
            wait_for_text(
                &fixture.server,
                "lbl-last-action",
                "last_action=double_click",
            );

            let scroll_ref = semantic_ref_by_name(&snapshot, "scroll-tall", "scroll");
            let exhausted = fixture.driver.call(
                "browser_pointer",
                serde_json::json!({
                    "target_id": target,
                    "tab_id": tab,
                    "ref": scroll_ref,
                    "action": "scroll",
                    "input_route": "dom_event",
                    "delta_y": -240,
                    "session": session,
                }),
            );
            assert_eq!(
                exhausted.action_effect(),
                Some("refused"),
                "{}",
                exhausted.raw
            );
            assert!(
                exhausted.text().contains("browser_action_unavailable"),
                "{}",
                exhausted.raw
            );
            assert_eq!(
                fixture.server.text("lbl-scroll-offset").as_deref(),
                Some("scroll_offset=0")
            );

            let scrolled = fixture.driver.call(
                "browser_pointer",
                serde_json::json!({
                    "target_id": target,
                    "tab_id": tab,
                    "ref": scroll_ref,
                    "action": "scroll",
                    "input_route": "dom_event",
                    "delta_y": 240,
                    "session": session,
                }),
            );
            assert_eq!(
                scrolled.action_effect(),
                Some("unverifiable"),
                "{}",
                scrolled.raw
            );
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if fixture
                    .server
                    .text("lbl-scroll-offset")
                    .is_some_and(|value| value != "scroll_offset=0")
                {
                    break;
                }
                assert!(Instant::now() < deadline, "scroll oracle did not change");
                thread::sleep(Duration::from_millis(25));
            }

            let dragged = fixture.driver.call(
                "browser_pointer",
                serde_json::json!({
                    "target_id": target,
                    "tab_id": tab,
                    "ref": semantic_ref_by_name(&snapshot, "drag-source", "pointer"),
                    "destination_ref": semantic_ref_by_name(&snapshot, "drop-target", "pointer"),
                    "action": "drag",
                    "input_route": "dom_event",
                    "session": session,
                }),
            );
            assert_eq!(
                dragged.action_effect(),
                Some("unverifiable"),
                "{}",
                dragged.raw
            );
            wait_for_text(&fixture.server, "drag-status", "drag_status=dropped");
            Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
        })
    });
}

fn run_download(spec: &BrowserSpec) {
    let scenario = format!("{}-{}-standalone-download", std::env::consts::OS, spec.name);
    execute_case(case(&spec.name, "browser_download"), |evidence| {
        let mut fixture =
            launch_browser_with_html(spec, &scenario, standalone_browser_completeness_html());
        *evidence = recording_evidence(fixture.driver.recording_dir());
        let session = format!("standalone-download-{}", fixture.pid);
        prepare_same_space_attachment(&mut fixture, &session);
        run_with_background_oracles(&mut fixture, |fixture| {
            let (target, tab, snapshot) = bind(fixture, &session);
            // Sandboxed browser packages such as Ubuntu's Chromium snap use a
            // private /tmp namespace. A temporary directory under HOME remains
            // visible to both the browser and the driver while still being
            // removed automatically when the fixture exits.
            let home = std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(PathBuf::from)
                .expect("browser E2E home directory");
            let destination = tempfile::Builder::new()
                // Snap grants ordinary home-directory access but intentionally
                // excludes arbitrary dotfiles and hidden directories.
                .prefix("cua-e2e-download-")
                .tempdir_in(home)
                .expect("create approved download directory");
            let canonical =
                std::fs::canonicalize(destination.path()).expect("canonical download directory");
            let downloaded = fixture.driver.call(
                "browser_download",
                serde_json::json!({
                    "target_id": target,
                    "tab_id": tab,
                    "ref": ref_by_label(&snapshot, "id=standalone-download"),
                    "destination_root": canonical,
                    "session": session,
                }),
            );
            assert_eq!(
                downloaded.structured()["status"],
                "completed",
                "{}",
                downloaded.raw
            );
            let entries = std::fs::read_dir(destination.path())
                .expect("read approved download directory")
                .collect::<Result<Vec<_>, _>>()
                .expect("enumerate approved download directory");
            assert_eq!(entries.len(), 1, "expected one completed download");
            let bytes = std::fs::read(entries[0].path()).expect("read completed download");
            assert_eq!(bytes, b"CUA_DRIVER_BROWSER_DOWNLOAD_FIXTURE_V1\n");
            assert_eq!(
                downloaded.structured()["bytes"],
                bytes.len() as u64,
                "{}",
                downloaded.raw
            );
            let public = downloaded.raw.to_string();
            assert!(!public.contains(&destination.path().display().to_string()));
            assert!(!public.contains("fixture.txt"));
            assert!(!public.contains(fixture.server.download_url()));
            Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
        })
    });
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
            "same_bounds_binding_ambiguous",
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
            let attached_before = prepare_same_space_attachment(&mut fixture, &session).is_some();
            run_with_background_oracles(&mut fixture, |fixture| {
                if !attached_before {
                    let started = fixture
                        .driver
                        .call("start_session", serde_json::json!({ "session": session }));
                    assert!(!started.is_error(), "start_session failed: {}", started.raw);
                }
                let prepared = fixture.driver.call(
                    "browser_prepare",
                    serde_json::json!({
                        "pid": fixture.pid as i64,
                        "window_id": fixture.window_id,
                        "session": session,
                        "strategy": {"kind": "existing_profile"},
                    }),
                );
                if attached_before {
                    assert_same_space_background_refusal(&prepared);
                } else {
                    assert_eq!(prepared.structured()["status"], "ok", "{}", prepared.raw);
                    assert_eq!(
                        prepared.structured()["action"],
                        "attached_existing_profile",
                        "{}",
                        prepared.raw
                    );
                }
                let refused = fixture.driver.call(
                    "get_browser_state",
                    serde_json::json!({
                        "pid": fixture.pid as i64,
                        "window_id": fixture.window_id,
                        "session": session,
                    }),
                );
                assert_eq!(
                    refused.structured()["refusal"]["code"],
                    "browser_binding_ambiguous",
                    "{}",
                    refused.raw
                );
                wait_for_text(&fixture.server, "lbl-counter", "counter=0");
                wait_for_text(&second_server, "lbl-counter", "counter=0");
                Observation::refused(
                    RefusalCode::BrowserBindingAmbiguous,
                    vec![OracleKind::FixtureState],
                    refused.text(),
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

fn run_type_replace(spec: &BrowserSpec) {
    let scenario = format!(
        "{}-{}-standalone-type-replace",
        std::env::consts::OS,
        spec.name
    );
    execute_case(case(&spec.name, "browser_type_replace"), |evidence| {
        let base_html = standalone_fixture_html();
        assert!(
            base_html.contains("</body>"),
            "standalone fixture body marker missing"
        );
        let html = base_html.replace(
            "</body>",
            r#"<input type="email" id="email-input" data-cua-id="email-input"
                      aria-label="email-input" value="old@example.com" />
                <input type="date" id="date-input" data-cua-id="date-input"
                      aria-label="date-input" value="2026-12-13" />
                <input type="range" id="range-input" data-cua-id="range-input"
                      aria-label="range-input" value="42" />
                <div id="rich-editor" data-cua-id="rich-editor"
                      aria-label="rich-editor" contenteditable="true"></div>
                </body>"#,
        );
        let mut fixture = launch_browser_with_html(spec, &scenario, html);
        *evidence = recording_evidence(fixture.driver.recording_dir());
        let session = format!("standalone-type-replace-{}", fixture.pid);
        prepare_same_space_attachment(&mut fixture, &session);
        run_with_background_oracles(&mut fixture, |fixture| {
            let (target, tab, snapshot) = bind(fixture, &session);
            let input_ref = ref_by_label(&snapshot, "id=txt-input");
            let number_input_ref = ref_by_label(&snapshot, "id=number-input");
            let email_input_ref = ref_by_label(&snapshot, "id=email-input");
            let range_input_ref = ref_by_label(&snapshot, "id=range-input");
            let date_input_ref = ref_by_label(&snapshot, "id=date-input");
            let rich_editor_ref = ref_by_label(&snapshot, "id=rich-editor");

            let txt_input_ref = input_ref.clone();
            let mut type_text =
                |input_ref: &str, text: &str, replace: Option<bool>, mode: Option<&str>| {
                    let mut args = serde_json::json!({
                        "target_id": target,
                        "tab_id": tab,
                        "ref": input_ref,
                        "text": text,
                        "session": session,
                    });
                    if let Some(replace) = replace {
                        args["replace"] = serde_json::json!(replace);
                    }
                    if let Some(mode) = mode {
                        args["mode"] = serde_json::json!(mode);
                    }
                    let response = fixture.driver.call("browser_type", args);
                    // Only a plain text field or a contenteditable reads back
                    // its typed text: email and number values are sanitized,
                    // and an empty text has nothing to read back.
                    let reads_back = input_ref == txt_input_ref || input_ref == rich_editor_ref;
                    let effect = if reads_back && !text.is_empty() {
                        "confirmed"
                    } else {
                        "unverifiable"
                    };
                    assert_eq!(response.action_effect(), Some(effect), "{}", response.raw);
                    response
                };

            // The default must keep appending. This is the control: without it
            // a passing replace case could simply mean the tool always sets.
            type_text(&input_ref, "first", None, None);
            wait_for_value(&fixture.server, "txt-input", "first");
            type_text(&input_ref, "second", None, None);
            wait_for_value(&fixture.server, "txt-input", "firstsecond");

            // replace=true sets the field instead of extending it. The narrow
            // action result does not duplicate page state; the fixture is the
            // independent postcondition oracle.
            let replaced = type_text(&input_ref, "third🙂", Some(true), None);
            wait_for_value(&fixture.server, "txt-input", "third🙂");
            assert_eq!(
                replaced.action_effect(),
                Some("confirmed"),
                "{}",
                replaced.raw
            );
            assert!(replaced.structured().get("replaced_chars").is_none());

            // The trusted keystroke path replaces through the same selection.
            let replaced_unicode = type_text(&input_ref, "fourth", Some(true), Some("keystrokes"));
            wait_for_value(&fixture.server, "txt-input", "fourth");
            assert_eq!(
                replaced_unicode.action_effect(),
                Some("confirmed"),
                "{}",
                replaced_unicode.raw
            );

            // Empty text with replace=true is the only way to clear a field.
            let cleared = type_text(&input_ref, "", Some(true), None);
            wait_for_value(&fixture.server, "txt-input", "");
            assert_eq!(
                cleared.action_effect(),
                Some("unverifiable"),
                "{}",
                cleared.raw
            );

            // Email and number inputs support select(), but expose no selection
            // offsets. Both input paths must replace, clear, and refill them.
            for (id, input_ref, first, second) in [
                (
                    "email-input",
                    &email_input_ref,
                    "first@example.com",
                    "next@example.com",
                ),
                ("number-input", &number_input_ref, "123", "456"),
            ] {
                for mode in ["insert_text", "keystrokes"] {
                    for text in [first, second, "", first, "", ""] {
                        type_text(input_ref, text, Some(true), Some(mode));
                        wait_for_value(&fixture.server, id, text);
                    }
                }
            }

            // A half-entered exponent is visible text even though value is
            // empty. Check Chromium's badInput flag, not just the value oracle.
            let page_ws = cdp_page_websocket_for_url(fixture.cdp_port, fixture.server.page_url());
            for mode in ["insert_text", "keystrokes"] {
                type_text(&number_input_ref, "", Some(true), Some(mode));
                type_text(&number_input_ref, "1e", None, Some("keystrokes"));
                let invalid_number = harness_cdp_call_at_url(
                    &page_ws,
                    "Runtime.evaluate",
                    serde_json::json!({
                        "expression": "(() => { const n = document.getElementById('number-input'); return {value:n.value,badInput:n.validity.badInput}; })()",
                        "returnByValue": true,
                    }),
                );
                assert_eq!(
                    invalid_number["result"]["value"],
                    serde_json::json!({"value":"","badInput":true})
                );
                type_text(&number_input_ref, "5", Some(true), Some(mode));
                wait_for_value(&fixture.server, "number-input", "5");
                type_text(&number_input_ref, "", Some(true), Some(mode));
                type_text(&number_input_ref, "1e", None, Some("keystrokes"));
                type_text(&number_input_ref, "", Some(true), Some(mode));
                let cleared_number = harness_cdp_call_at_url(
                    &page_ws,
                    "Runtime.evaluate",
                    serde_json::json!({
                        "expression": "document.getElementById('number-input').validity.badInput",
                        "returnByValue": true,
                    }),
                );
                assert_eq!(
                    cleared_number["result"]["value"], false,
                    "hidden numeric buffer was not cleared: {cleared_number}"
                );
                type_text(&number_input_ref, "5", None, Some(mode));
                wait_for_value(&fixture.server, "number-input", "5");
            }

            // Email sanitizes value while its editor retains whitespace.
            // Clearing must delete that selection, including whitespace alone.
            for mode in ["insert_text", "keystrokes"] {
                for text in [" first@example.com ", "   "] {
                    type_text(&email_input_ref, text, Some(true), Some(mode));
                    wait_for_value(&fixture.server, "email-input", text.trim());
                    type_text(&email_input_ref, "", Some(true), Some(mode));
                    wait_for_value(&fixture.server, "email-input", "");
                    let cleared_selection = harness_cdp_call_at_url(
                        &page_ws,
                        "Runtime.evaluate",
                        serde_json::json!({
                            "expression": "document.getSelection().toString()",
                            "returnByValue": true,
                        }),
                    );
                    assert_eq!(
                        cleared_selection["result"]["value"], "",
                        "email editor retained text: {cleared_selection}"
                    );
                }
            }

            // A contenteditable's innerText collapses the run of spaces and
            // keeps the trailing one as a non-breaking space; it still confirms.
            type_text(&rich_editor_ref, "a  b ", None, None);

            // A date input reaches selection but cannot expose a verified
            // text selection. A slider is rejected by the earlier editability
            // check. Neither may be admitted just because offsets are null.
            for (input_ref, id, value, code) in [
                (
                    &date_input_ref,
                    "date-input",
                    "2026-12-13",
                    "browser_action_unavailable",
                ),
                (
                    &range_input_ref,
                    "range-input",
                    "42",
                    "browser_input_trust_unavailable",
                ),
            ] {
                let unsupported = fixture.driver.call(
                    "browser_type",
                    serde_json::json!({
                        "target_id": target,
                        "tab_id": tab,
                        "ref": input_ref,
                        "text": "7",
                        "replace": true,
                        "session": session,
                    }),
                );
                assert_eq!(
                    unsupported.action_effect(),
                    Some("refused"),
                    "{}",
                    unsupported.raw
                );
                assert_eq!(
                    unsupported.structured()["error"]["code"],
                    code,
                    "{}",
                    unsupported.raw
                );
                wait_for_value(&fixture.server, id, value);
            }

            Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
        })
    });
}

/// #7736: `browser_type` with a trailing newline on a single-line input
/// presses a real Enter (#7732), so the enclosing form submits. Covered on the
/// selected tab of a background window and on an inactive tab, where the
/// Enter only lands under focus emulation, in both typing modes.
fn run_type_trailing_newline(spec: &BrowserSpec) {
    let scenario = format!(
        "{}-{}-standalone-type-trailing-newline",
        std::env::consts::OS,
        spec.name
    );
    execute_case(
        case(&spec.name, "browser_type_trailing_newline"),
        |evidence| {
            let mut fixture =
                launch_browser_with_html(spec, &scenario, standalone_submit_form_html());
            *evidence = recording_evidence(fixture.driver.recording_dir());
            let session = format!("standalone-type-trailing-newline-{}", fixture.pid);
            let _ = bind(&mut fixture, &session);
            let second_server =
                BrowserFixtureServer::start(&standalone_submit_form_html().replace(
                    "<title>cua-driver Web Harness</title>",
                    "<title>cua-driver Background Harness</title>",
                ));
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

            // Chromium does not always honor createTarget(background=true);
            // select the first tab explicitly so the second one is inactive.
            bring_harness_page_to_front(fixture.cdp_port, fixture.server.page_url());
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
                let state = loop {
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
                        "trailing-newline bind did not enumerate both tabs: {}",
                        state.raw
                    );
                    thread::sleep(Duration::from_millis(100));
                };
                assert_eq!(state.structured()["binding_quality"], "exact");
                let target = state.structured()["target_id"]
                    .as_str()
                    .expect("trailing-newline target")
                    .to_owned();
                let tabs = state.structured()["tabs"]
                    .as_array()
                    .expect("trailing-newline tab list");
                let tab_for = |url: &str| {
                    tabs.iter()
                        .find(|tab| tab["url"] == url)
                        .and_then(|tab| tab["tab_id"].as_str())
                        .unwrap_or_else(|| panic!("no tab for {url}: {}", state.raw))
                        .to_owned()
                };
                let active_tab = tab_for(fixture.server.page_url());
                let inactive_tab = tab_for(second_server.page_url());

                let mut type_line = |tab: &str, text: &str, mode: &str| {
                    let snapshot = fixture.driver.call(
                        "get_browser_state",
                        serde_json::json!({
                            "target_id": target,
                            "tab_id": tab,
                            "session": session,
                        }),
                    );
                    assert_eq!(snapshot.structured()["status"], "ok", "{}", snapshot.raw);
                    let input_ref = ref_by_label(&snapshot, "id=standalone-submit-input");
                    let typed = fixture.driver.call(
                        "browser_type",
                        serde_json::json!({
                            "target_id": target,
                            "tab_id": tab,
                            "ref": input_ref,
                            "text": text,
                            "mode": mode,
                            "session": session,
                        }),
                    );
                    assert_eq!(typed.action_effect(), Some("unverifiable"), "{}", typed.raw);
                    // The closed action contract drops tool-specific fields such as
                    // `enter_pressed`; the summary keeps the producer's text.
                    assert!(
                        typed.structured()["summary"]
                            .as_str()
                            .is_some_and(|summary| summary.contains("pressed Enter")),
                        "{}",
                        typed.raw
                    );
                    assert!(typed.structured().get("enter_pressed").is_none());
                };

                // The selected tab of a background window, default mode.
                type_line(&active_tab, "active-line\n", "insert_text");
                wait_for_text(
                    &fixture.server,
                    "standalone-submit-status",
                    "submits=1:active-line",
                );
                wait_for_text(&fixture.server, "standalone-submit-enter", "enter=trusted");
                wait_for_value(&fixture.server, "standalone-submit-input", "active-line");

                // An inactive tab: both modes, each submitting exactly once.
                type_line(&inactive_tab, "inactive-line\n", "insert_text");
                wait_for_text(
                    &second_server,
                    "standalone-submit-status",
                    "submits=1:inactive-line",
                );
                wait_for_text(&second_server, "standalone-submit-enter", "enter=trusted");
                type_line(&inactive_tab, "inactive-keys\n", "keystrokes");
                wait_for_text(
                    &second_server,
                    "standalone-submit-status",
                    "submits=2:inactive-lineinactive-keys",
                );
                // The newline was pressed, not typed into the value.
                wait_for_value(
                    &second_server,
                    "standalone-submit-input",
                    "inactive-lineinactive-keys",
                );

                // Typing into one tab must not submit the other.
                wait_for_text(
                    &fixture.server,
                    "standalone-submit-status",
                    "submits=1:active-line",
                );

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
                    .expect("verified trailing-newline tab list");
                assert!(
                    tabs.iter().any(|tab| {
                        tab["active"] == true && tab["url"] == fixture.server.page_url()
                    }),
                    "the first tab must remain selected: {}",
                    verified.raw
                );
                assert!(
                    tabs.iter().any(|tab| {
                        tab["active"] == false && tab["url"] == second_server.page_url()
                    }),
                    "the second tab must remain unselected: {}",
                    verified.raw
                );
                Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
            })
        },
    );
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
standalone_browser_test!(
    standalone_browser_trust_gated_dom_click,
    run_trust_gated_dom_click
);
standalone_browser_test!(standalone_browser_semantic_state, run_semantic_state);
standalone_browser_test!(standalone_browser_background_type, run_background_type);
standalone_browser_test!(standalone_browser_type_replace, run_type_replace);
standalone_browser_test!(
    standalone_browser_type_trailing_newline,
    run_type_trailing_newline
);
#[cfg(target_os = "macos")]
standalone_browser_test!(
    standalone_browser_native_omnibox_select_all,
    run_native_omnibox_select_all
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
    standalone_browser_background_canvas_pixel_click,
    run_background_canvas_pixel_click
);
#[cfg(target_os = "macos")]
standalone_browser_test!(
    standalone_browser_background_web_popup_pixel_click,
    run_background_web_popup_pixel_click
);
standalone_browser_test!(standalone_browser_trusted_click, run_trusted_click);
standalone_browser_test!(
    standalone_browser_trusted_click_covered_ref,
    run_trusted_click_covered_ref
);
standalone_browser_test!(
    standalone_browser_prepare_isolated,
    run_prepare_isolated_launch
);
standalone_browser_test!(
    standalone_browser_reduced_motion_policy,
    run_reduced_motion_policy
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
    standalone_browser_existing_profile_setup,
    run_existing_profile_setup
);
#[cfg(target_os = "linux")]
standalone_browser_test!(
    standalone_browser_generic_wayland_existing_profile_refusal,
    run_generic_wayland_existing_profile_refusal
);
standalone_browser_test!(standalone_browser_stale_ref, run_stale_ref);
standalone_browser_test!(standalone_browser_frames, run_frame_roundtrip);
standalone_browser_test!(standalone_browser_multi_tab, run_multi_tab);
standalone_browser_test!(standalone_browser_same_title_tabs, run_same_title_tabs);
standalone_browser_test!(standalone_browser_dialogs, run_dialogs);
standalone_browser_test!(
    standalone_browser_owned_permission_prompt,
    run_browser_owned_permission_prompt
);
#[cfg(target_os = "linux")]
standalone_browser_test!(
    standalone_browser_dialog_background_refusal,
    run_dialog_background_refusal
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
standalone_browser_test!(standalone_browser_upload, run_upload);
standalone_browser_test!(standalone_browser_pointer_actions, run_pointer_actions);
standalone_browser_test!(standalone_browser_download, run_download);
standalone_browser_test!(
    standalone_browser_window_collision,
    run_two_window_collision
);
