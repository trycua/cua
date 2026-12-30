//! `cua-image`: OCI images for the cua SDK.
//!
//! * [`registry`] — pull/push via `oci-client` with credentials from env,
//!   docker config and credential helpers (a pull asks the helper only after
//!   the registry refuses it anonymously), rate-limit retries, streaming
//!   verified blob downloads/uploads, multi-arch indexes.
//! * [`cache`] — content-addressed local cache at `~/.cua/images`.
//! * [`containerdisk`] — KubeVirt containerDisk (`FROM scratch` +
//!   `/disk/disk.img`) extract/pack, and a [`cua_vmm::DiskResolver`] so the
//!   QEMU backend boots `ImageSource::Oci` refs.
//! * [`detect`] — classify a reference (containerDisk, rootfs, Lume, other macOS).
//! * [`public`] - which registries are on the public internet, and reading
//!   them with nobody's login.
//! * [`resolve`] — the one resolver: reference + backend + arch to a pinned
//!   variant (`ResolvedImage`), used by every SDK and the daemon.
//! * [`canonical`] — `ghcr.io/trycua/{linux,windows,macos}`, their tiers
//!   (`-slim`, full, `-xcode`), Omarchy and their aliases.
//! * [`catalog`] — the shared image catalog (`libs/images/sandbox-images.json`).
//! * [`rootfs`] — gVisor/container rootfs tar pack/unpack (with whiteouts).
//! * [`media_types`] — Lume/Tart/agoda/QEMU/OCI media types and detection.
//! * [`spec`] — the `images.cua.ai/v1alpha1` Image resource (schemars).
//! * [`builder`] — local builder: boot under `cua-vmm`, apply layers through a
//!   [`cua_vmm::GuestExec`], pack as containerDisk and/or rootfs, push.
//! * [`build`] — what a layered build on a registry base is
//!   ([`build::BuildSpec`]) and the content-addressed names and recipes it gets.
//! * [`pinned`] - the release files guests download, by version and SHA-256.
//! * [`sidecar`] — extra containers next to a sandbox and the rules every
//!   provider applies to them.

pub mod auth;
pub mod build;
pub mod builder;
pub mod cache;
pub mod canonical;
pub mod catalog;
pub mod containerdisk;
pub mod detect;
pub mod digest;
pub mod dockerfile;
pub mod error;
pub mod layout;
pub mod manifest;
pub mod media_types;
pub mod pinned;
pub mod public;
pub mod publish;
pub mod registry;
pub mod resolve;
pub mod rootfs;
pub mod sidecar;
pub mod spec;
pub mod testing;
mod untar;
pub mod windows;

pub use auth::{normalize_registry, registry_of};
pub use cache::ImageCache;
pub use containerdisk::ContainerDiskResolver;
pub use cua_vmm::{GuestExec, RegistryCredentials};
pub use error::{ImageError, InvalidArgument, Result};
pub use layout::{PackedImage, push_multiarch};
pub use registry::{ManifestSource, RegistryClient};
pub use resolve::{Backend, ResolvedImage, Variant, resolve};
pub use rootfs::RootfsLayerResolver;
pub use spec::ImageResource;
