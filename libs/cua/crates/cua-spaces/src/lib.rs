//! Cua Spaces: interactive sandboxes on any image, and everything a person
//! or an agent does with one. cua-spacesd, when the image runs it, adds
//! the desktop, shell, files, streaming and teleport primitives.
//!
//! This crate replaces `apps/cua-spaces/mcp/spaces_mcp.py` (and
//! `agent_harness.py`) as the Spaces core. It is plain async Rust over the cua
//! SDK crates: [`cua_spacesd_client`] for every guest call,
//! [`cua_sandbox_core`] for local sandboxes. Cua Cloud (`cloud:<name>`) has
//! ended: its Spaces fail with [`cua_sandbox_core::CLOUD_ENDED`]. `cua-daemon` hosts it
//! (and serves [`mcp`] as `cua daemon mcp`); `cua-sdk` wraps it for UniFFI;
//! the Tauri app links it directly.
//!
//! ```no_run
//! # async fn demo() -> cua_spaces::Result<()> {
//! use cua_spaces::Spaces;
//! let spaces = Spaces::builder().build();
//! let info = spaces.add("http://127.0.0.1:3211", Some("token".into()), None).await?;
//! let space = spaces.space(&info.id).await?;
//! println!("{}", space.bash("uname -a", std::time::Duration::from_secs(30)).await?.render());
//! # Ok(()) }
//! ```
//!
//! ## Model
//!
//! - A **Space** is any sandbox (any image), or a direct URL that answers
//!   either a cua-spacesd `GetCapabilities` handshake or MCP
//!   `initialize`. Lifecycle, declared services, tunnels, public URLs and
//!   generic MCP (`list_tools`/`call_tool` with `service=`) need no
//!   spacesd; without one the capability set is empty. Ids are sandbox refs:
//!   `local:<name>`, `cloud:<name>`, `direct:<host:port>`,
//!   `relay:<machine-id>` ([`SpaceId`]; legacy `space://…` ids still parse).
//! - [`Spaces`] is the registry (`~/.cua/spaces.json`, tokens in a separate
//!   0600 `spaces-credentials.json`) and the two ways to get a Space:
//!   [`Spaces::create`] (a new sandbox, local or in the cloud) and
//!   [`Spaces::add`] (an existing machine by address).
//! - [`Space`] is a connected handle. Every spacesd primitive checks the
//!   feature it needs first ([`Space::require`]) and fails fast with
//!   [`Error::CapabilityMissing`] naming it.
//!
//! ## Modules (Cargo features, all on by default)
//!
//! | Feature | Module | What |
//! |---|---|---|
//! | always | [`exec`], [`services`] | `bash`, `write`, driver tools |
//! | always | [`app_icon`] | the icon the guest desktop shows for a window's app |
//! | `spaces-files` | [`files`], [`walk`] | upload / download / `send_file` (ReceiveFiles, gitignore-aware) |
//! | `spaces-stream` | [`stream`] | targets, media tickets, [`stream::StreamSession`] |
//! | `spaces-presence` | [`presence`] | join, roster, cursors |
//! | `spaces-hotspot` | [`hotspot`] | reverse-SOCKS egress through this host |
//! | `spaces-volume` | [`volume`] | Cua Volume mounted in a Space's guest, served from this host |
//! | `spaces-agents` | [`agents`] | agent CLIs as detached, tagged env processes |
//! | `mcp` / `mcp-http` | [`mcp`] | the Spaces MCP server over stdio / streamable HTTP |
//! | `mcp-client` | [`client`] | the typed MCP client + `cua.control.session/1` conformance |
//! | always | [`routines`], [`groups`] | recurring Bot tasks and group chats (app model, no Space calls) |

// The MCP tool dispatcher (agents included) builds deep futures; their
// Send check needs more than the default recursion depth on newer rustc.
#![recursion_limit = "256"]

pub mod app_icon;
/// A hash-chained audit log (the share audit).
pub mod audit;
mod bounded;
pub mod build;
pub mod child_creates;
pub mod children;
#[cfg(feature = "mcp-client")]
pub mod client;
pub mod clipboard;
/// Spaces in your own cloud account: a cloud sandbox (`cua_sandbox_core::byoc`)
/// shown as its relay machine.
pub mod cloud;
pub mod creating;
pub mod dial_backoff;
pub mod durable;
pub mod egress;
/// The elastic pool: placement and scaling over your devices and clouds.
pub mod elastic;
pub mod error;
pub mod exec;
pub mod fork_batch;
pub mod groups;
pub mod host_jobs;
pub mod host_spaces;
pub mod id;
pub mod instance;
pub mod keep;
pub mod lifetimes;
pub mod lines;
pub mod list_watch;
pub mod listing;
mod local_load;
pub mod mesh;
pub use cua_spaces_contract::names;
pub mod named_volumes;
pub mod network;
pub mod operator;
pub mod pool_checkpoints;
pub mod prewarm;
pub mod quarantine;
/// Whether a Space can take work now (`spaces.reach`), asked before work is handed to it.
pub mod reach;
pub mod registry;
pub mod relay;
pub mod rename;
mod repo_cache;
pub mod resources;
pub mod route;
pub mod routines;
pub mod services;
pub mod sleep;
pub mod snapshots;
mod space;
pub mod space_jobs;
mod spaces;
mod state_file;
pub mod thumbnails;
pub mod tree;
mod turns;

#[cfg(feature = "spaces-agents")]
pub mod agents;
/// Exits: where a Space's internet traffic leaves ("Exit through").
#[cfg(feature = "spaces-hotspot")]
pub mod exit;
/// Extension points for the capabilities that ship with Cua Spaces
/// (teleport, the Cua Volume, persistent agents).
#[cfg(feature = "mcp")]
pub mod extension;
#[cfg(feature = "spaces-files")]
pub mod files;
/// The host's ports at `localhost` inside a Space.
#[cfg(feature = "spaces-hotspot")]
pub mod host_ports;
#[cfg(feature = "spaces-hotspot")]
pub mod hotspot;
#[cfg(feature = "spaces-agents")]
pub mod install_cache;
/// Host services job members reach on their loopback (`JobSpec::services`).
#[cfg(feature = "spaces-hotspot")]
pub mod job_services;
#[cfg(feature = "mcp")]
pub mod mcp;
/// The tree overlay: the members of one tree reach each other across your
/// machines, over the mesh.
#[cfg(feature = "spaces-hotspot")]
pub mod overlay;
/// How a Space's traffic reaches the account's other computers (the mesh's
/// chosen path, and a pin).
pub mod paths;
#[cfg(feature = "spaces-presence")]
pub mod presence;
pub mod reattach;
/// Sharing a Space with other accounts, to watch or to edit, through the
/// relay.
#[cfg(feature = "spaces-agents")]
pub mod share;
pub mod sharing;
/// The Keyvault seam and the whole `request_site_login` tool: sign in to a
/// site in a Space with a saved password, approved by the user.
pub mod site_login;
#[cfg(feature = "spaces-spawn")]
pub mod spawn;
#[cfg(feature = "spaces-stream")]
pub mod stream;
#[cfg(feature = "spaces-stream")]
pub mod stream_registry;
/// The Keyvault broker seam the `teleport_app` MCP tool routes delivery
/// through (the daemon supplies the implementation).
pub mod teleport_broker;
#[cfg(feature = "mcp")]
pub mod thread_route;
/// What a Space's network looks like: tree names, the host, the exit.
pub mod topology;
/// Containers in a VM's tree (the tree hub).
#[cfg(feature = "spaces-hotspot")]
pub mod tree_hub;
/// How a container reaches the members of its tree that are not containers
/// on this computer.
#[cfg(feature = "spaces-hotspot")]
pub mod tree_proxy;
#[cfg(feature = "spaces-volume")]
pub mod volume;
#[cfg(feature = "spaces-files")]
pub mod walk;

pub use app_icon::{AppIcon, IconRequest};
pub use creating::{CancelOutcome, CancelState};
pub use cua_vmm::experiments;
pub use error::{Error, Result};
pub use id::{Provider, SpaceId};
pub use listing::{LIST_WAIT, ListProgress, SpaceListing};
pub use relay::{RelayAccount, RelayMachine};
pub use route::{ChannelRoute, Transport};
pub use sharing::{BulkResult, SpaceSharing, TeamShare};
pub use space::{
    IssueEndpoint, SPACESD_FEATURE, ServiceSource, Space, SpaceInfo, SpacePower, SpaceResize,
    SpaceService,
};
pub use spaces::{
    CreatePhase, CreateProgress, DEFAULT_PROBE_TIMEOUT, PendingSpace, ProgressSink,
    RecoveredCreate, RecoveryOutcome, SpaceCreate, SpaceCreated, Spaces, SpacesBuilder,
    expects_spacesd, is_generated_name, sanitize_label,
};

/// The Spaces tool contract (manifest, input types).
pub use cua_spaces_contract as contract;
/// The spacesd client.
pub use cua_spacesd_client;
