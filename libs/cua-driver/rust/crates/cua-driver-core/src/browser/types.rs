// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Shared, serde-friendly value types for the browser-tool surface.
//!
//! These types cross the core ↔ platform-adapter boundary, so they are
//! deliberately conservative: plain data, explicit proof fields (never
//! implicit booleans buried in strings), and `serde` derives throughout
//! so adapters and structured tool output share one shape.

use serde::{Deserialize, Serialize};

/// A rectangle in screen coordinates. Platform adapters MUST normalize
/// native window bounds into the same coordinate space CDP's
/// `Browser.getWindowBounds` reports (device-independent pixels, origin
/// at the top-left of the primary display) before handing them to core —
/// correlation compares the two spaces directly.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// Whether every edge of `self` is within `tolerance` device pixels of
    /// `other`. Tolerance absorbs shadow/inset differences between the
    /// native window server rect and CDP's outer window rect.
    pub fn approx_eq(&self, other: &Rect, tolerance: f64) -> bool {
        (self.x - other.x).abs() <= tolerance
            && (self.y - other.y).abs() <= tolerance
            && (self.width - other.width).abs() <= tolerance
            && (self.height - other.height).abs() <= tolerance
    }
}

/// Rendering-engine family of a classified browser process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserEngineFamily {
    Chromium,
    Gecko,
    Webkit,
    Unknown,
}

/// Browser product identity attested by the platform adapter. Engine family
/// alone is insufficient for acting setup because Chromium products expose
/// different internal URLs and accessibility labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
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
    #[default]
    Other,
}

/// Platform adapter's verdict on whether a pid is a browser and which
/// engine family it belongs to. `supports_cdp` is the gate for the whole
/// browser-tool route in v1 (Chromium-family only).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowserClassification {
    pub is_browser: bool,
    pub engine: BrowserEngineFamily,
    /// Stable product identity used for product-specific setup policy.
    #[serde(default)]
    pub product_kind: BrowserProduct,
    /// Human-readable product name, e.g. "Google Chrome", "Microsoft Edge".
    pub product: Option<String>,
    /// Release channel when known, e.g. "stable", "canary".
    pub channel: Option<String>,
    /// Process role proven by the platform adapter. Product identity alone is
    /// not enough to distinguish a personal standalone browser from an
    /// embedded Chromium host or a renderer/utility helper.
    #[serde(default)]
    pub process_role: BrowserProcessRole,
    /// Whether this browser can expose a DevTools (CDP) endpoint at all.
    pub supports_cdp: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BrowserProcessRole {
    StandaloneConsumer,
    EmbeddedApplication,
    Helper,
    #[default]
    Unknown,
}
impl BrowserProduct {
    pub fn process_role(self, helper: bool) -> BrowserProcessRole {
        use BrowserProcessRole::*;
        if helper {
            return Helper;
        }
        match self {
            Self::Electron => EmbeddedApplication,
            Self::GoogleChrome
            | Self::Chromium
            | Self::MicrosoftEdge
            | Self::Brave
            | Self::Vivaldi
            | Self::Opera
            | Self::Arc
            | Self::Dia
            | Self::Helium => StandaloneConsumer,
            Self::Other | Self::Firefox | Self::Safari => Unknown,
        }
    }
}

impl BrowserClassification {
    /// Build capability and role from the native process identity alone. An
    /// endpoint or profile grant is separate evidence, never inferred here.
    pub fn from_process(
        name: &str,
        product_kind: BrowserProduct,
        process_role: BrowserProcessRole,
        chromium: bool,
        fallback: BrowserEngineFamily,
        channel: impl FnOnce() -> Option<String>,
    ) -> Self {
        let engine = if chromium {
            BrowserEngineFamily::Chromium
        } else {
            fallback
        };
        Self {
            is_browser: engine != BrowserEngineFamily::Unknown,
            engine,
            product_kind,
            product: (!name.is_empty()).then(|| name.to_owned()),
            channel: (process_role == BrowserProcessRole::StandaloneConsumer)
                .then(channel)
                .flatten(),
            process_role,
            supports_cdp: chromium,
        }
    }
}

/// How a platform adapter proved that a native window belongs to a pid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeOwnershipMethod {
    /// The OS window server reports the window's owning pid directly.
    WindowServerOwner,
    /// The accessibility tree ties the window element to the pid.
    AccessibilityOwner,
    /// Some other platform-attested mechanism (documented in `detail`).
    PlatformAttested,
}

/// Explicit proof that a native window is owned by a specific process.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeOwnershipProof {
    pub method: NativeOwnershipMethod,
    /// Pid the OS attributes the window to. Core refuses when this does
    /// not equal the caller-supplied pid.
    pub owner_pid: i64,
    pub detail: Option<String>,
}

/// Native window metadata used for exact CDP-window correlation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeWindowInfo {
    pub pid: i64,
    pub window_id: u64,
    pub title: String,
    /// Bounds normalized to CDP's coordinate space — see [`Rect`].
    pub bounds: Rect,
    /// Whether the platform can attest that `bounds` are complete and in
    /// the normalized coordinate space. False forces title-only,
    /// read-only correlation even if the numeric values happen to match.
    pub geometry_exact: bool,
    pub ownership: NativeOwnershipProof,
    #[serde(default)]
    pub title_shape: NativeTitleShape,
}

/// How a native window's title shows its active tab's title.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeTitleShape {
    /// The title contains the whole tab title, as in "<tab title> - <product>".
    #[default]
    Full,
    /// "<profile>: <tab title>", cut short with a trailing ellipsis (Dia on macOS).
    ProfilePrefixedTruncated,
}

/// How a platform adapter proved that a loopback DevTools endpoint is
/// owned by the target browser process (and not an unrelated listener).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndpointOwnershipMethod {
    /// The listening loopback socket's owning pid was resolved via the
    /// OS socket table and matches the browser pid (or a child of it).
    ListeningSocketPid,
    /// The port was read from the profile's `DevToolsActivePorts` file
    /// belonging to the browser's own user-data dir.
    DevtoolsActivePortsFile,
    /// The driver itself launched the browser with the debugging port,
    /// so ownership is known by construction.
    SpawnedByDriver,
    /// Some other platform-attested mechanism (documented in `detail`).
    PlatformAttested,
}

/// How the platform located an endpoint. This is provenance, not authority:
/// a path or socket owned by Chrome still requires an existing-profile grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EndpointTransport {
    SpawnedExact,
    DevToolsActivePort,
    #[default]
    LegacyJsonVersion,
    EmbeddedDescendant,
}

/// Core's authorization verdict for a bound endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndpointAccessClass {
    DriverOwned,
    ExistingProfileApproved,
    EmbeddedApplication,
    ExternalConsumerBrowser,
}

/// Explicit proof of DevTools-endpoint ownership.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EndpointOwnershipProof {
    pub method: EndpointOwnershipMethod,
    /// Stable process identity the platform attributed the endpoint to. For a
    /// platform-proven browser process tree this is the authorized tree root;
    /// `listener_pid` may retain the exact child socket owner. Core refuses
    /// with `browser_endpoint_owner_mismatch` when this does not equal the
    /// target pid.
    pub owner_pid: i64,
    /// Exact process that owned the listening socket when the platform can
    /// prove it separately from the stable authorization root. Isolated
    /// browser launch uses this to follow a promoted runtime process without
    /// weakening later endpoint authorization to exact-listener equality.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listener_pid: Option<i64>,
    pub detail: Option<String>,
}

/// A discovered, owned DevTools browser endpoint. `ws_url` must be a
/// loopback `ws://` URL — core validates this before connecting.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OwnedEndpoint {
    /// Browser-level WebSocket URL, e.g.
    /// `ws://127.0.0.1:9222/devtools/browser/<uuid>`.
    pub ws_url: String,
    pub http_port: Option<u16>,
    #[serde(default)]
    pub transport: EndpointTransport,
    pub ownership: EndpointOwnershipProof,
}

/// A point-in-time identity fingerprint for a process. Used to detect
/// pid reuse between binding and mutation.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProcessFingerprint {
    pub pid: i64,
    /// OS process start time in platform-native ticks/units. The unit is
    /// opaque to core — only equality matters.
    pub start_time: Option<u64>,
    /// Executable path when the platform can resolve it.
    pub executable: Option<String>,
}

impl ProcessFingerprint {
    /// Whether `other` plausibly identifies the same process instance.
    /// Any field known on both sides must match exactly; a field unknown
    /// on either side is not treated as a match signal, so two
    /// fingerprints that share only the pid still match ONLY if neither
    /// side ever learned a start time / executable. This is the
    /// conservative reading: a platform that can report start times will
    /// always report them, so a disagreement or a newly-missing value
    /// means the process identity can no longer be proven.
    pub fn matches(&self, other: &ProcessFingerprint) -> bool {
        if self.pid != other.pid {
            return false;
        }
        match (&self.start_time, &other.start_time) {
            (Some(a), Some(b)) if a != b => return false,
            (Some(_), None) | (None, Some(_)) => return false,
            _ => {}
        }
        match (&self.executable, &other.executable) {
            (Some(a), Some(b)) if a != b => return false,
            _ => {}
        }
        true
    }
}

/// How well a native window was correlated to a CDP target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BindingQuality {
    /// Unique bounds correlation or an independently attested one-native /
    /// one-CDP-window cardinality proof. The only quality that permits mutation.
    Exact,
    /// Title-only correlation. Read-only: mutations are refused.
    Heuristic,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_tolerance_is_inclusive() {
        let a = Rect::new(0.0, 0.0, 800.0, 600.0);
        let b = Rect::new(8.0, 0.0, 800.0, 600.0);
        assert!(a.approx_eq(&b, 8.0), "diff exactly at tolerance matches");
        assert!(!a.approx_eq(&b, 7.9), "diff beyond tolerance refuses");
    }

    #[test]
    fn fingerprint_pid_reuse_is_detected() {
        let bound = ProcessFingerprint {
            pid: 100,
            start_time: Some(11111),
            executable: Some("/opt/chrome".into()),
        };
        let same = bound.clone();
        assert!(bound.matches(&same));

        // Same pid, different start time — classic pid reuse.
        let reused = ProcessFingerprint {
            start_time: Some(22222),
            ..bound.clone()
        };
        assert!(!bound.matches(&reused));

        // Start time became unknowable — identity can't be proven anymore.
        let degraded = ProcessFingerprint {
            start_time: None,
            ..bound.clone()
        };
        assert!(!bound.matches(&degraded));

        let other_pid = ProcessFingerprint {
            pid: 101,
            ..bound.clone()
        };
        assert!(!bound.matches(&other_pid));

        let other_exe = ProcessFingerprint {
            executable: Some("/opt/other".into()),
            ..bound
        };
        assert!(!bound.matches(&other_exe));
    }

    #[test]
    fn endpoint_listener_pid_is_wire_compatible_and_optional() {
        let legacy = serde_json::json!({
            "method": "listening_socket_pid",
            "owner_pid": 42,
            "detail": "legacy proof"
        });
        let proof: EndpointOwnershipProof =
            serde_json::from_value(legacy).expect("deserialize legacy endpoint proof");
        assert_eq!(proof.owner_pid, 42);
        assert_eq!(proof.listener_pid, None);
        assert!(serde_json::to_value(&proof)
            .expect("serialize endpoint proof")
            .get("listener_pid")
            .is_none());

        let with_listener = EndpointOwnershipProof {
            listener_pid: Some(43),
            ..proof
        };
        assert_eq!(
            serde_json::to_value(with_listener).expect("serialize listener proof")["listener_pid"],
            43
        );
    }

    #[test]
    fn browser_product_helium_has_stable_public_name() {
        assert_eq!(
            serde_json::to_value(BrowserProduct::Helium).expect("serialize Helium product"),
            "helium"
        );
    }

    #[test]
    fn endpoint_transport_and_access_class_have_stable_public_names() {
        assert_eq!(
            serde_json::to_value(EndpointTransport::DevToolsActivePort)
                .expect("serialize endpoint transport"),
            "dev_tools_active_port"
        );
        assert_eq!(
            serde_json::to_value(EndpointAccessClass::ExistingProfileApproved)
                .expect("serialize endpoint access class"),
            "existing_profile_approved"
        );
    }
}
