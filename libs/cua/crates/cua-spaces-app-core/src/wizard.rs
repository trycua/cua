// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! New Space: the image catalog, which placements, kinds and runtimes an
//! image offers, and the step-by-step wizard (System, Resources, Options,
//! Summary) with its "Connect by address" form.
//!
//! "Run on" is one menu of every machine that can host the Space
//! ([`placement_options`]): This Mac, your machines that provide Spaces
//! (relay and direct hosts, from the SDK's `Spaces.hosts()`; disabled with
//! why while offline or at a limit), and, with the "Your cloud" experiment,
//! your connected clouds ("AWS · us-west-2"). Choosing one sets the
//! create's `on`: `local`, `host:<machine>` or the cloud's word.
//!
//! The images come from ONE file, `libs/images/sandbox-images.json`, which
//! the docs generator also renders, so the apps and the docs cannot drift.
//! Only `published` entries are offered.

use crate::model::{Location, Runtime, SpaceKind, SpaceOs};
use crate::spaces::sidebar::Fact;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, OnceLock, RwLock};

const IMAGES_JSON: &str = include_str!("../../../../images/sandbox-images.json");

/// The image list's local engine.
///
/// JSON is a plain word: `container`, `qemu`, `lume`, or the name of an
/// external runtime provider ([`LocalEngine::External`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum LocalEngine {
    /// A container (gVisor when installed, else runc).
    Container,
    /// A QEMU VM.
    Qemu,
    /// A Lume VM.
    Lume,
    /// An external runtime provider installed on this Mac, by its name
    /// ([`ExternalRuntimeInfo::name`]).
    External(String),
}

impl LocalEngine {
    /// Tile description.
    pub fn label(&self) -> String {
        match self {
            LocalEngine::Container => "Linux, on this Mac".into(),
            LocalEngine::Qemu => "QEMU virtual machine on this Mac".into(),
            LocalEngine::Lume => "Lume virtual machine (Apple silicon)".into(),
            LocalEngine::External(n) => format!("{} on this Mac", external_runtime_label(n)),
        }
    }

    /// [`Self::label`] in a shell on `os` ("Linux, on this PC").
    pub fn label_on(&self, os: SpaceOs) -> String {
        Self::on(self.label(), os)
    }

    /// The engine as a developer names it, for the Summary's Advanced rows
    /// (the plain [`Self::label`] everywhere else).
    pub fn technical_label_on(&self, os: SpaceOs) -> String {
        match self {
            LocalEngine::Container => {
                Self::on("Container on this Mac (gVisor when installed)".into(), os)
            }
            _ => self.label_on(os),
        }
    }

    fn on(label: String, os: SpaceOs) -> String {
        if os == SpaceOs::Macos {
            label
        } else {
            label.replace("this Mac", os.this_machine_lower())
        }
    }

    /// The `local_status().backends` that run it (an external runtime
    /// provider's doctor check is named after it).
    pub fn backends(&self) -> Vec<String> {
        let names: &[&str] = match self {
            LocalEngine::Container => &["container", "managed", "docker", "runsc"],
            LocalEngine::Qemu => &["qemu", "qemudocker"],
            LocalEngine::Lume => &["lume"],
            LocalEngine::External(n) => return vec![n.clone()],
        };
        names.iter().map(|n| n.to_string()).collect()
    }

    /// The JSON word.
    pub fn as_str(&self) -> &str {
        match self {
            LocalEngine::Container => "container",
            LocalEngine::Qemu => "qemu",
            LocalEngine::Lume => "lume",
            LocalEngine::External(n) => n,
        }
    }

    /// Parses the JSON word; `None` for one no engine or provider can have.
    pub fn parse(word: &str) -> Option<Self> {
        Some(match word {
            "container" => LocalEngine::Container,
            "qemu" => LocalEngine::Qemu,
            "lume" => LocalEngine::Lume,
            w if crate::model::valid_runtime_word(w) => LocalEngine::External(w.to_string()),
            _ => return None,
        })
    }
}

impl Serialize for LocalEngine {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for LocalEngine {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let word = String::deserialize(deserializer)?;
        LocalEngine::parse(&word)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown local engine `{word}`")))
    }
}

/// An image an external runtime provider offers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalImage {
    /// The reference to create a Space from.
    pub reference: String,
    /// A short title.
    pub title: String,
    /// The provider's default image.
    pub default: bool,
}

/// An external runtime provider installed on this Mac, as `cua runtime
/// doctor` reports it ([`external_runtimes_from_doctor`]). Registered with
/// [`set_external_runtimes`], its images join the New Space catalog in a
/// group of their own and run only on this Mac.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalRuntimeInfo {
    /// Its name: the runtime word a create passes (`acme`).
    pub name: String,
    /// The name it gives itself ("macOS VMs"), else its name.
    pub label: String,
    /// One line about it, when it gave one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// What its Spaces present as (a micro VM is a virtual machine).
    pub kind: SpaceKind,
    /// The guest operating systems it runs (`macos`, `linux`, `windows`).
    #[serde(default)]
    pub os: Vec<String>,
    /// The guest architectures it runs (`arm64`, `amd64`).
    #[serde(default)]
    pub arch: Vec<String>,
    /// It can create Spaces now.
    pub ready: bool,
    /// Its doctor's one line.
    #[serde(default)]
    pub detail: String,
    /// The images it offers.
    #[serde(default)]
    pub images: Vec<ExternalImage>,
}

/// One `external` entry of the doctor's JSON report, as written.
#[derive(Deserialize)]
struct DoctorExternal {
    #[serde(default)]
    name: String,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    os: Vec<String>,
    #[serde(default)]
    arch: Vec<String>,
    #[serde(default)]
    images: Vec<ExternalImage>,
    #[serde(default)]
    ready: bool,
    #[serde(default)]
    detail: String,
    #[serde(default)]
    ignored: Option<String>,
}

/// The external runtime providers in a `cua runtime doctor` JSON report
/// (its `external` list), in report order. Entries for ignored
/// executables, names that are not runtime words (or name a built-in
/// engine) and unknown kinds are skipped; anything unexpected is an empty
/// list.
pub fn external_runtimes_from_doctor(report_json: &str) -> Vec<ExternalRuntimeInfo> {
    let Ok(report) = serde_json::from_str::<serde_json::Value>(report_json) else {
        return vec![];
    };
    let Some(list) = report.get("external").and_then(|v| v.as_array()) else {
        return vec![];
    };
    let mut out: Vec<ExternalRuntimeInfo> = Vec::new();
    for entry in list {
        let Ok(e) = serde_json::from_value::<DoctorExternal>(entry.clone()) else {
            continue;
        };
        let builtin = !matches!(Runtime::parse(&e.name), Some(Runtime::Other(_)))
            || !matches!(LocalEngine::parse(&e.name), Some(LocalEngine::External(_)));
        if e.ignored.is_some() || builtin || out.iter().any(|o| o.name == e.name) {
            continue;
        }
        let kind = match e.kind.as_str() {
            "container" => SpaceKind::Container,
            "vm" | "microvm" => SpaceKind::Vm,
            _ => continue,
        };
        let label = match e.display_name.trim() {
            "" => e.name.clone(),
            l => l.to_string(),
        };
        out.push(ExternalRuntimeInfo {
            label,
            description: Some(e.description.trim().to_string()).filter(|d| !d.is_empty()),
            kind,
            os: e.os,
            arch: e.arch,
            ready: e.ready,
            detail: e.detail,
            images: e
                .images
                .into_iter()
                .filter(|i| !i.reference.trim().is_empty())
                .collect(),
            name: e.name,
        });
    }
    out
}

struct Registered {
    runtimes: Vec<ExternalRuntimeInfo>,
    catalog: Arc<Catalog>,
}

fn registered() -> &'static RwLock<Registered> {
    static REGISTERED: OnceLock<RwLock<Registered>> = OnceLock::new();
    REGISTERED.get_or_init(|| {
        RwLock::new(Registered {
            runtimes: vec![],
            catalog: Arc::new(with_external(base_catalog(), &[])),
        })
    })
}

/// Registers the external runtime providers installed on this Mac (from
/// [`external_runtimes_from_doctor`]) for the whole process: their images
/// join the catalog, and [`Runtime::Other`] and [`LocalEngine::External`]
/// take their labels. An empty list removes them again.
pub fn set_external_runtimes(runtimes: Vec<ExternalRuntimeInfo>) {
    let mut r = registered().write().unwrap_or_else(|e| e.into_inner());
    if r.runtimes == runtimes {
        return;
    }
    r.catalog = Arc::new(with_external(base_catalog(), &runtimes));
    r.runtimes = runtimes;
}

/// The external runtime providers registered with
/// [`set_external_runtimes`] (none until then).
pub fn external_runtimes() -> Vec<ExternalRuntimeInfo> {
    registered()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .runtimes
        .clone()
}

/// A registered provider's label, else `name` itself.
pub fn external_runtime_label(name: &str) -> String {
    registered()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .runtimes
        .iter()
        .find(|r| r.name == name)
        .map_or_else(|| name.to_string(), |r| r.label.clone())
}

/// The doctor line of a registered provider, when it gave one.
fn external_runtime_detail(name: &str) -> Option<String> {
    registered()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .runtimes
        .iter()
        .find(|r| r.name == name)
        .map(|r| r.detail.trim().to_string())
        .filter(|d| !d.is_empty())
}

/// The catalog's image tier (canonical images only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageTier {
    /// The minimum that passes `cua-spacesd doctor --strict` (what CI runs).
    Slim,
    /// The default: slim plus dev tooling.
    Full,
    /// macOS: full plus one pinned Xcode.
    Xcode,
    /// Linux: slim plus the Docker engine, a VM with dockerd up at boot.
    Docker,
}

/// One image of the catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxImage {
    /// OCI ref.
    #[serde(rename = "ref")]
    pub image_ref: String,
    /// Group id.
    pub group: String,
    /// OS.
    pub os: SpaceOs,
    /// Display name.
    pub name: String,
    /// Container or VM.
    pub variant: SpaceKind,
    /// One line.
    pub summary: String,
    /// Runs cua-spacesd (streams).
    pub spacesd: bool,
    /// Local engine.
    pub local: Option<LocalEngine>,
    /// `slim`, `full` or `xcode` (canonical images only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<ImageTier>,
    /// Offered in pickers.
    pub published: bool,
    /// `windows-iso`: nothing is pulled; the image is built on this computer
    /// on first use (an unattended Windows install). Offered in pickers
    /// though not published.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_build: Option<String>,
    /// The guest's distribution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub distro: Option<ImageDistro>,
    /// Platforms it is built for (`amd64`, `arm64`); empty when unknown.
    #[serde(default)]
    pub arch: Vec<String>,
    /// How big it is per platform, when measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sizes: Option<ImageSizes>,
    /// `false`: its guest cannot use GPU acceleration.
    #[serde(default = "offered")]
    pub gpu: bool,
}

/// The guest distribution a catalog image names: its id picks the OS icon
/// and its name is the System fact until the Space reports its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageDistro {
    /// `ubuntu`, `omarchy`, `macos`, `windows`.
    pub id: String,
    /// Pretty name ("Ubuntu 24.04", "Omarchy").
    pub name: String,
}

/// An image's sizes per platform, measured from its published manifests
/// at `digest` (`scripts/images/record-image-sizes.py`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageSizes {
    /// The digest they were measured at.
    pub digest: String,
    /// One row per platform.
    pub platforms: Vec<PlatformSize>,
}

/// One platform's sizes, in bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformSize {
    /// `amd64` or `arm64`.
    pub arch: String,
    /// The platform manifest's digest.
    pub manifest: String,
    /// What a pull downloads.
    pub download: u64,
    /// What the pulled image takes on the host.
    pub unpacked: u64,
    /// The disk the Space sees (a VM's virtual disk; a container's root
    /// filesystem).
    pub disk: u64,
}

/// A titled group of images.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageGroup {
    /// Group id.
    pub id: String,
    /// Title.
    pub label: String,
    /// Published images.
    pub images: Vec<SandboxImage>,
}

#[derive(Deserialize)]
struct ImageFile {
    groups: Vec<GroupEntry>,
    images: Vec<SandboxImage>,
}

#[derive(Deserialize)]
struct GroupEntry {
    id: String,
    label: String,
    /// `false` keeps the group out of the pickers (benchmark images).
    #[serde(default = "offered")]
    picker: bool,
}

fn offered() -> bool {
    true
}

struct Catalog {
    /// Every entry, published or not (to name unpublished refs).
    all: Vec<SandboxImage>,
    images: Vec<SandboxImage>,
    groups: Vec<ImageGroup>,
}

/// The catalog of `libs/images/sandbox-images.json` alone.
fn base_catalog() -> &'static Catalog {
    static CATALOG: OnceLock<Catalog> = OnceLock::new();
    CATALOG.get_or_init(|| {
        let file: ImageFile =
            serde_json::from_str(IMAGES_JSON).expect("libs/images/sandbox-images.json parses");
        let all = file.images;
        let offered: Vec<&str> = file
            .groups
            .iter()
            .filter(|g| g.picker)
            .map(|g| g.id.as_str())
            .collect();
        let images: Vec<SandboxImage> = all
            .iter()
            .filter(|i| {
                (i.published || i.local_build.is_some()) && offered.contains(&i.group.as_str())
            })
            .cloned()
            .collect();
        let groups = file
            .groups
            .into_iter()
            .filter(|g| g.picker)
            .map(|g| ImageGroup {
                images: images.iter().filter(|i| i.group == g.id).cloned().collect(),
                id: g.id,
                label: g.label,
            })
            .filter(|g| !g.images.is_empty())
            .collect();
        Catalog {
            all,
            images,
            groups,
        }
    })
}

/// `base` with one group per external runtime provider after it: the
/// images it offers for a guest OS the apps know, run only on this Mac.
fn with_external(base: &Catalog, runtimes: &[ExternalRuntimeInfo]) -> Catalog {
    let mut catalog = Catalog {
        all: base.all.clone(),
        images: base.images.clone(),
        groups: base.groups.clone(),
    };
    for r in runtimes {
        let Some(os) = r.os.first().and_then(|o| SpaceOs::parse(o)) else {
            continue;
        };
        let group = format!("runtime:{}", r.name);
        let images: Vec<SandboxImage> = r
            .images
            .iter()
            .filter(|i| !catalog.all.iter().any(|a| a.image_ref == i.reference))
            .map(|i| SandboxImage {
                image_ref: i.reference.clone(),
                group: group.clone(),
                os,
                name: match i.title.trim() {
                    "" => r.label.clone(),
                    t => t.to_string(),
                },
                variant: r.kind,
                summary: r.description.clone().unwrap_or_else(|| r.label.clone()),
                spacesd: true,
                local: Some(LocalEngine::External(r.name.clone())),
                tier: None,
                published: true,
                local_build: None,
                distro: None,
                arch: r.arch.clone(),
                sizes: None,
                // An external runtime takes no GPU option.
                gpu: false,
            })
            .collect();
        if images.is_empty() {
            continue;
        }
        // The provider's default image first.
        let mut images = images;
        images.sort_by_key(|i| {
            !r.images
                .iter()
                .any(|e| e.default && e.reference == i.image_ref)
        });
        catalog.all.extend(images.iter().cloned());
        catalog.images.extend(images.iter().cloned());
        catalog.groups.push(ImageGroup {
            id: group,
            label: r.label.clone(),
            images,
        });
    }
    catalog
}

/// The catalog the wizard offers: the image file's, then the registered
/// external runtime providers' ([`set_external_runtimes`]).
fn catalog() -> Arc<Catalog> {
    registered()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .catalog
        .clone()
}

/// Every image the pickers show, in file order.
pub fn picker_images() -> Vec<SandboxImage> {
    catalog().images.clone()
}

/// The picker images grouped as the file groups them.
pub fn picker_groups() -> Vec<ImageGroup> {
    catalog().groups.clone()
}

/// A published image by ref.
pub fn find_image(image_ref: &str) -> Option<SandboxImage> {
    catalog()
        .images
        .iter()
        .find(|i| i.image_ref == image_ref)
        .cloned()
}

/// `(repository, tag, digest)` of an image reference.
fn split_ref(reference: &str) -> (&str, Option<&str>, Option<&str>) {
    let (name, digest) = match reference.trim().split_once('@') {
        Some((n, d)) => (n, Some(d)),
        None => (reference.trim(), None),
    };
    match name.rsplit_once(':') {
        Some((repo, tag)) if !tag.contains('/') => (repo, Some(tag), digest),
        _ => (name, None, digest),
    }
}

/// What the catalog says about `image_ref` through `fact`: the entry with
/// that exact ref (published or not), else the entries of its repository
/// the ref pins (a digest: all of them; a dated pin such as
/// `24.04-slim-20260926-abc1234`: the tags it extends) when they agree.
/// `None` for images the catalog does not list, or another version of a
/// listed one.
fn catalog_fact<T: PartialEq>(image_ref: &str, fact: impl Fn(&SandboxImage) -> T) -> Option<T> {
    let all = &catalog().all;
    if let Some(i) = all.iter().find(|i| i.image_ref == image_ref.trim()) {
        return Some(fact(i));
    }
    let (repo, tag, _) = split_ref(image_ref);
    let mut candidates = all.iter().filter(|i| {
        let (r, t, _) = split_ref(&i.image_ref);
        r == repo
            && match (tag, t) {
                (None, _) => true,
                (Some(tag), Some(listed)) => tag.starts_with(&format!("{listed}-")),
                (Some(_), None) => false,
            }
    });
    let first = fact(candidates.next()?);
    candidates.all(|i| fact(i) == first).then_some(first)
}

/// The distribution the catalog names for `image_ref` (see
/// [`catalog_fact`]).
pub fn image_distro(image_ref: &str) -> Option<ImageDistro> {
    catalog_fact(image_ref, |i| i.distro.clone()).flatten()
}

/// Whether the catalog lists `image_ref` as built on this computer on first
/// use (`local_build`) rather than pulled.
pub fn image_builds_locally(image_ref: &str) -> bool {
    catalog_fact(image_ref, |i| i.local_build.is_some()).unwrap_or(false)
}

/// Container or VM, as the catalog lists `image_ref`.
pub fn image_kind(image_ref: &str) -> Option<SpaceKind> {
    catalog_fact(image_ref, |i| i.variant)
}

/// The platforms the catalog lists for `image_ref` (empty when unknown).
pub fn image_arch(image_ref: &str) -> Vec<String> {
    catalog_fact(image_ref, |i| i.arch.clone()).unwrap_or_default()
}

/// The image field's placeholder: the shape of a reference.
pub const IMAGE_PLACEHOLDER: &str = "ghcr.io/org/app:tag";

fn path_component_ok(c: &str) -> bool {
    // `[a-z0-9]+((\.|_|__|-+)[a-z0-9]+)*`
    let b = c.as_bytes();
    let alnum = |x: u8| x.is_ascii_lowercase() || x.is_ascii_digit();
    if b.is_empty() || !alnum(b[0]) || !alnum(b[b.len() - 1]) {
        return false;
    }
    let mut i = 0;
    while i < b.len() {
        if alnum(b[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < b.len() && !alnum(b[i]) {
            i += 1;
        }
        let sep = &c[start..i];
        let ok = sep == "." || sep == "_" || sep == "__" || sep.bytes().all(|x| x == b'-');
        if !ok {
            return false;
        }
    }
    true
}

fn domain_ok(d: &str) -> bool {
    let (host, port) = match d.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (d, None),
    };
    !host.is_empty()
        && host.split('.').all(|l| {
            !l.is_empty()
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes().all(|x| x.is_ascii_alphanumeric() || x == b'-')
        })
        && port.is_none_or(|p| (1..=5).contains(&p.len()) && p.bytes().all(|x| x.is_ascii_digit()))
}

fn tag_ok(t: &str) -> bool {
    let b = t.as_bytes();
    (1..=128).contains(&b.len())
        && (b[0].is_ascii_alphanumeric() || b[0] == b'_')
        && b.iter()
            .all(|&x| x.is_ascii_alphanumeric() || x == b'_' || x == b'.' || x == b'-')
}

fn digest_ok(d: &str) -> bool {
    let Some((alg, hex)) = d.split_once(':') else {
        return false;
    };
    !alg.is_empty()
        && alg
            .bytes()
            .all(|x| x.is_ascii_lowercase() || x.is_ascii_digit() || b"+._-".contains(&x))
        && hex.len() >= 32
        && hex.bytes().all(|x| x.is_ascii_hexdigit())
}

/// Checks an image reference the person typed. `None` when it can be
/// created (a preset, or any well-formed `[registry/]name[:tag][@digest]`
/// the catalog does not list); otherwise one line saying what is wrong.
pub fn validate_image_ref(text: &str) -> Option<String> {
    let r = text.trim();
    let malformed = || Some(format!("Not an image reference, like {IMAGE_PLACEHOLDER}."));
    if r.is_empty() {
        return Some(format!("Enter an image, like {IMAGE_PLACEHOLDER}."));
    }
    if r.chars().any(char::is_whitespace) {
        return Some("An image reference has no spaces.".into());
    }
    if let Some(e) = catalog().all.iter().find(|i| i.image_ref == r) {
        return (!e.published && e.local_build.is_none())
            .then(|| "This image is not published yet.".into());
    }
    let (name_tag, digest) = match r.split_once('@') {
        Some((n, d)) => (n, Some(d)),
        None => (r, None),
    };
    if digest.is_some_and(|d| !digest_ok(d)) {
        return malformed();
    }
    let slash = name_tag.rfind('/').map_or(0, |i| i + 1);
    let (name, tag) = match name_tag[slash..].rfind(':') {
        Some(i) => (&name_tag[..slash + i], Some(&name_tag[slash + i + 1..])),
        None => (name_tag, None),
    };
    if tag.is_some_and(|t| !tag_ok(t)) || name.is_empty() || name.len() > 255 {
        return malformed();
    }
    let mut parts: Vec<&str> = name.split('/').collect();
    if parts.len() > 1 {
        let first = parts[0];
        if first.contains('.') || first.contains(':') || first == "localhost" {
            if !domain_ok(first) {
                return malformed();
            }
            parts.remove(0);
        }
    }
    if parts
        .iter()
        .any(|c| c.bytes().any(|x| x.is_ascii_uppercase()))
    {
        return Some("Use lowercase letters in the image name.".into());
    }
    if !parts.iter().all(|c| path_component_ok(c)) {
        return malformed();
    }
    None
}

/// The presets matching what is typed, grouped as the file groups them.
/// Every whitespace-separated word must appear (any case) in the ref or
/// the name; an empty query matches everything.
pub fn image_suggestions(query: &str) -> Vec<ImageGroup> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    catalog()
        .groups
        .iter()
        .map(|g| ImageGroup {
            id: g.id.clone(),
            label: g.label.clone(),
            images: g
                .images
                .iter()
                .filter(|i| {
                    let hay = format!("{} {}", i.image_ref, i.name).to_lowercase();
                    words.iter().all(|w| hay.contains(w.as_str()))
                })
                .cloned()
                .collect(),
        })
        .filter(|g| !g.images.is_empty())
        .collect()
}

/// Whether `image` can run in `on`. An external runtime provider's image
/// runs only on this Mac.
pub fn can_place(image: &SandboxImage, on: Location) -> bool {
    if matches!(image.local, Some(LocalEngine::External(_))) {
        return on == Location::Local;
    }
    match on {
        Location::Local => image.local.is_some(),
        // Whether the connected cloud runs it is its own answer
        // ([`cloud_offer`]); every image is a candidate. A machine of
        // yours runs it with its own runtimes ([`host_refusal`]); Auto picks
        // one of those (or this Mac) that can.
        Location::Yours | Location::Host | Location::Auto => true,
    }
}

/// What "Your cloud" says while no cloud is connected.
pub const YOUR_CLOUD_CONNECT_DETAIL: &str = "Connect AWS, Google Cloud, Hetzner or Modal.";

/// The link that opens the "Connect a cloud" sheet.
pub const CONNECT_CLOUD_LABEL: &str = "Connect a cloud\u{2026}";

/// What one connected cloud can run for an image family, and at what cost
/// (a `cloud_status` provider's `kinds` row).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudOffer {
    /// The image family: `linux`, `linux-slim`, `linux-vm`, `windows`,
    /// `omarchy`, `macos`.
    pub image: String,
    /// `container` or `vm`.
    #[serde(default)]
    pub kind: String,
    /// Whether it can run there.
    pub supported: bool,
    /// Why not (one line), or a note.
    #[serde(default)]
    pub reason: String,
    /// The machine type the cloud picks (`t4g.medium`).
    #[serde(default)]
    pub machine_type: String,
    /// Estimated US dollars per hour while it runs.
    #[serde(default)]
    pub usd_per_hour: f64,
}

/// A connected cloud (a `cloud_status` provider with `connected`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectedCloud {
    /// The SDK's `on` word: `aws`, `gcp`, `hetzner`, `modal`.
    pub name: String,
    /// `AWS`, `Google Cloud`, `Modal`.
    pub title: String,
    /// "AWS \u{b7} us-west-2".
    pub label: String,
    /// It is the default location (`default.on`).
    #[serde(default)]
    pub is_default: bool,
    /// Hours after which a Space there deletes itself (0: never).
    #[serde(default)]
    pub ttl_hours: u32,
    /// What it runs.
    #[serde(default)]
    pub offers: Vec<CloudOffer>,
}

/// One limit of a host that provides Spaces and how much of it is used
/// (`HostSpacesCapacity`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostLimit {
    /// `spaces` (every Space it provides), `macos_vms` (macOS VMs on that
    /// Mac), or [`HOST_SHARING_STOPPED`] (not a limit: its owner stopped
    /// sharing it).
    pub resource: String,
    /// In use now.
    pub used: u32,
    /// The limit (0: none).
    pub limit: u32,
    /// Why the limit exists, for people ("Apple's macOS license allows two
    /// macOS VMs per Mac").
    #[serde(default)]
    pub reason: String,
}

/// One of the user's machines that provides Spaces (the SDK's
/// `Spaces.hosts()`): a relay host, or one added by its Tailscale or LAN
/// address. New Space can create on it (`on="host:<id>"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceHost {
    /// What `on="host:<id>"` takes: the relay machine id, or the name a
    /// direct host was added as.
    pub id: String,
    /// Its name ("Mac mini").
    pub name: String,
    /// `relay` or `direct` (its Tailscale or LAN address).
    pub via: String,
    /// It is online: it answered just now, or the relay sees it connected
    /// (the Machines page says the same).
    pub online: bool,
    /// Its operating system (`macos`, `linux`, `windows`), when it answered.
    #[serde(default)]
    pub os: String,
    /// Its limits, when it answered; a [`HOST_SHARING_STOPPED`] entry when
    /// it is online and refused because its owner stopped sharing it.
    #[serde(default)]
    pub limits: Vec<HostLimit>,
    /// How busy it is, when it answered and reports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load: Option<HostLoad>,
}

/// How busy one of your machines is (its job runner's view).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostLoad {
    /// CPU it offers, in thousandths.
    pub millicpus_total: u32,
    /// Of that, free.
    pub millicpus_free: u32,
    /// Memory it offers (MiB).
    pub memory_total_mb: u64,
    /// Of that, free.
    pub memory_free_mb: u64,
    /// Spaces running there.
    pub spaces: u32,
    /// Why it takes nothing now (empty: it does).
    #[serde(default)]
    pub problem: String,
    /// The kinds it creates (`container`, `vm`, `microvm`), as it reports
    /// them; empty when it does not say.
    #[serde(default)]
    pub kinds: Vec<String>,
}

/// The one short line under a machine of yours in the sidebar: "Paused"
/// while it takes nothing, else "3 running · 40% CPU". `None` while it is
/// offline or reports no load.
pub fn host_load_text(host: &SpaceHost) -> Option<String> {
    let load = host.load.as_ref().filter(|_| host.online)?;
    if !load.problem.trim().is_empty() {
        return Some("Paused".into());
    }
    let running = format!("{} running", load.spaces);
    if load.millicpus_total == 0 {
        return Some(running);
    }
    let used = load.millicpus_total.saturating_sub(load.millicpus_free) as u64;
    let pct = (used * 100 + load.millicpus_total as u64 / 2) / load.millicpus_total as u64;
    Some(format!("{running} \u{b7} {pct}% CPU"))
}

/// The [`HostLimit::resource`] of a machine that is online but whose owner
/// stopped sharing it (`cua-spaces`' `STOPPED_SHARING`): not a count, its
/// `reason` (empty: the standard line) says what to do. It rides with the
/// limits because those cross the SDK, the daemon and the apps' FFI without
/// a change of their shapes.
pub const HOST_SHARING_STOPPED: &str = "sharing";

impl SpaceHost {
    /// The line that says it is online but its owner stopped sharing it,
    /// when it reported that: "Studio stopped sharing: ask its owner to
    /// Resume sharing (or run `cua host start` there)." `None` offline: it
    /// is offline then, whatever it last said.
    pub fn stopped_sharing(&self) -> Option<String> {
        if !self.online {
            return None;
        }
        let entry = self
            .limits
            .iter()
            .find(|l| l.resource == HOST_SHARING_STOPPED)?;
        let reason = entry.reason.trim().trim_end_matches('.');
        Some(if reason.is_empty() {
            format!(
                "{} stopped sharing: ask its owner to Resume sharing (or run `cua host start` there).",
                self.name
            )
        } else {
            format!("{reason}.")
        })
    }
}

/// Why `host` cannot create a Space of `image` now, as a short word for
/// the menu and one line: `(word, line)`. `None` when it can.
pub fn host_refusal(image: &SandboxImage, host: &SpaceHost) -> Option<(&'static str, String)> {
    if !host.online {
        return Some(("offline", format!("{} is offline.", host.name)));
    }
    if let Some(line) = host.stopped_sharing() {
        return Some(("not sharing", line));
    }
    if image.os == SpaceOs::Macos && !host.os.is_empty() && host.os != "macos" {
        return Some((
            "not a Mac",
            format!("{} cannot run macOS: it is not a Mac.", host.name),
        ));
    }
    let full = host.limits.iter().find(|l| {
        l.limit > 0
            && l.used >= l.limit
            && (l.resource == "spaces" || (l.resource == "macos_vms" && image.os == SpaceOs::Macos))
    })?;
    let why = full.reason.trim().trim_end_matches('.');
    Some((
        "at its limit",
        if why.is_empty() {
            format!(
                "{} is at its limit ({} of {}).",
                host.name, full.used, full.limit
            )
        } else {
            format!("{} is at its limit: {why}.", host.name)
        },
    ))
}

/// A setting that makes This Mac able to run the Space: shown when the
/// person chose to use only this Mac's own runtime and it is missing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeSwitch {
    /// The `cua config` setting: `runtime.lume`.
    pub setting: String,
    /// The value to set: `builtin`.
    pub value: String,
    /// The button: "Use built-in Lume".
    pub label: String,
    /// One line on what that does.
    pub detail: String,
}

/// One entry of the "Run on" menu: a machine that can host the Space.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlacementOption {
    /// What choosing it sets as the create's `on`: `auto`, `local`,
    /// `cloud`, `host:<machine>`, or a connected cloud's word (`aws`).
    pub id: String,
    /// The menu's text: "This Mac", "Mac mini", "Mac mini (offline)",
    /// "Mac mini (not sharing)", "AWS · us-west-2".
    pub label: String,
    /// Its group, in menu order (a separator between groups): `auto`,
    /// `this-mac`, `hosts`, `clouds`.
    pub group: String,
    /// Chosen.
    pub selected: bool,
    /// It can be chosen now (offline, not sharing, at its limit: not).
    pub enabled: bool,
    /// One line: why not, or what it runs (the tooltip).
    pub detail: String,
}

/// The image family a cloud prices (`linux`, `linux-slim`, `linux-vm`,
/// `windows`, `omarchy`, `macos`).
pub fn cloud_family(image: &SandboxImage) -> &'static str {
    let r = image.image_ref.to_ascii_lowercase();
    match image.os {
        SpaceOs::Unknown => "unknown",
        SpaceOs::Macos => "macos",
        SpaceOs::Windows => "windows",
        SpaceOs::Linux if r.contains("omarchy") => "omarchy",
        SpaceOs::Linux if image.variant == SpaceKind::Vm => "linux-vm",
        SpaceOs::Linux if r.contains("-slim") => "linux-slim",
        SpaceOs::Linux => "linux",
    }
}

/// What `cloud` offers for `image`, when it prices its family.
pub fn cloud_offer<'a>(image: &SandboxImage, cloud: &'a ConnectedCloud) -> Option<&'a CloudOffer> {
    let family = cloud_family(image);
    cloud.offers.iter().find(|o| o.image == family)
}

/// Why `cloud` cannot run `image` (one line), or `None` when it can.
/// Ends with the way around it: an agent can deploy the image on that cloud
/// itself and add the running machine as a Space.
pub fn cloud_refusal(image: &SandboxImage, cloud: &ConnectedCloud) -> Option<String> {
    let why = match cloud_offer(image, cloud) {
        Some(o) if o.supported => return None,
        Some(o) if !o.reason.is_empty() => o.reason.trim_end_matches('.').to_string(),
        _ => format!("{} does not run this image", cloud.title),
    };
    Some(format!(
        "{why}. Ask your agent to deploy the {} image on {} and add it with cua spaces add.",
        image.name, cloud.title
    ))
}

/// `About $0.03/hour` for a cloud's hourly estimate (`None`: unknown).
pub fn cloud_price_text(usd_per_hour: f64) -> Option<String> {
    if !usd_per_hour.is_finite() || usd_per_hour <= 0.0 {
        return None;
    }
    Some(if usd_per_hour < 0.005 {
        "Under $0.01/hour".to_string()
    } else {
        format!("About ${usd_per_hour:.2}/hour")
    })
}

/// When a Space in a cloud deletes itself: `After 8 hours`, `Never`.
pub fn ttl_text(ttl_hours: u32) -> String {
    match ttl_hours {
        0 => "Never".into(),
        1 => "After 1 hour".into(),
        h => format!("After {h} hours"),
    }
}

/// The connected clouds the wizard offers: all of them.
pub fn offered_clouds(env: &WizardEnv) -> &[ConnectedCloud] {
    &env.clouds
}

/// The connected cloud the wizard creates in: the chosen one, else the
/// default, else the first.
pub fn selected_cloud<'a>(state: &WizardState, env: &'a WizardEnv) -> Option<&'a ConnectedCloud> {
    let clouds = offered_clouds(env);
    state
        .cloud
        .as_deref()
        .and_then(|n| clouds.iter().find(|c| c.name == n))
        .or_else(|| clouds.iter().find(|c| c.is_default))
        .or_else(|| clouds.first())
}

/// The machine the wizard creates on (`Location::Host`): the chosen one,
/// while it is still listed.
pub fn selected_host<'a>(state: &WizardState, env: &'a WizardEnv) -> Option<&'a SpaceHost> {
    let id = state.host.as_deref()?;
    env.hosts.iter().find(|h| h.id == id)
}

/// The engines `image` runs on in `on`, the default first. An external
/// runtime provider's image runs only on that provider (never picked
/// automatically).
pub fn runtime_options(image: &SandboxImage, on: Location) -> Vec<Runtime> {
    match on {
        Location::Local => match &image.local {
            Some(LocalEngine::External(n)) => vec![Runtime::Other(n.clone())],
            Some(LocalEngine::Container) => vec![Runtime::Auto, Runtime::Gvisor, Runtime::Runc],
            Some(LocalEngine::Qemu) => vec![Runtime::Auto, Runtime::Qemu],
            Some(LocalEngine::Lume) => vec![Runtime::Auto, Runtime::Lume],
            None => vec![],
        },
        // The cloud picks the machine and the engine; a machine of yours
        // picks its engine (so does wherever Auto places it).
        Location::Yours | Location::Host | Location::Auto => vec![Runtime::Auto],
    }
}

fn family_of(image: &SandboxImage) -> &str {
    image
        .image_ref
        .strip_suffix("-disk")
        .unwrap_or(&image.image_ref)
}

/// A kind the image's family offers in a location, as the image offering it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KindOption {
    /// Container or VM.
    pub kind: SpaceKind,
    /// The image with that variant.
    pub image: SandboxImage,
}

/// The kinds `image` comes in that can run in `on` (`linux:24.04` and its
/// `-disk` VM variant are one family).
pub fn kind_options(image: &SandboxImage, on: Location) -> Vec<KindOption> {
    let family = family_of(image);
    [SpaceKind::Container, SpaceKind::Vm]
        .into_iter()
        .filter_map(|kind| {
            catalog()
                .images
                .iter()
                .find(|i| family_of(i) == family && i.variant == kind && can_place(i, on))
                .map(|i| KindOption {
                    kind,
                    image: i.clone(),
                })
        })
        .collect()
}

/// Whether `image` can boot as a microVM: a Linux container image (any OCI
/// rootfs), which a microVM boots with its own kernel.
pub fn microvm_capable(image: &SandboxImage) -> bool {
    image.os == SpaceOs::Linux
        && image.variant == SpaceKind::Container
        && image.local == Some(LocalEngine::Container)
}

/// The microVM runtimes ready on this machine (from the runtime doctor's
/// ready rows), in the order `auto` picks them: on a Mac cua's own monitor
/// before Apple's Containerization. `None` while not checked.
pub fn local_microvm_runtimes(env: &WizardEnv) -> Option<Vec<Runtime>> {
    microvm_runtimes_of(env.local_backends.as_deref())
}

fn microvm_runtimes_of(ready: Option<&[String]>) -> Option<Vec<Runtime>> {
    let ready = ready?;
    Some(
        [Runtime::Vz, Runtime::Containerization, Runtime::Firecracker]
            .into_iter()
            .filter(|r| ready.iter().any(|b| b == r.as_str()))
            .collect(),
    )
}

/// Whether one of your machines says it creates microVMs.
pub fn host_runs_microvm(host: &SpaceHost) -> bool {
    host.load
        .as_ref()
        .is_some_and(|l| l.kinds.iter().any(|k| k == SpaceKind::Microvm.as_str()))
}

/// The microVM runtime a machine of yours uses: Apple's Containerization on
/// a Mac, Firecracker on Linux (what its job runner offers).
fn host_microvm_runtime(host: &SpaceHost) -> Option<Runtime> {
    match host.os.as_str() {
        "macos" => Some(Runtime::Containerization),
        "linux" => Some(Runtime::Firecracker),
        _ => None,
    }
}

/// Why a microVM cannot run where the Space would, as a phrase after
/// "MicroVM" ("needs macOS 26"). `None` while this machine is being
/// checked.
#[derive(Debug, Clone, PartialEq, Eq)]
enum MicrovmBlock {
    /// This machine's runtimes are not read yet.
    Checking,
    /// Why not, as a phrase after "MicroVM".
    Why(String),
}

impl MicrovmBlock {
    /// The disabled tile's one line.
    fn detail(&self) -> String {
        match self {
            MicrovmBlock::Checking => OFFER_NOT_CHECKED.to_string(),
            MicrovmBlock::Why(w) => {
                let mut c = w.chars();
                match c.next() {
                    Some(f) => format!("{}{}.", f.to_uppercase(), c.as_str()),
                    None => String::new(),
                }
            }
        }
    }
}

/// Why this machine cannot run microVMs, from its runtime doctor (`os` is
/// its system): a Mac needs Apple silicon and macOS 26 (or cua's own
/// monitor), Linux needs KVM and passt (Firecracker installs on first
/// use), Windows has no microVMs.
fn local_microvm_block(env: &WizardEnv, os: SpaceOs) -> MicrovmBlock {
    let probe = LocalProbe {
        backends: env.local_backends.as_deref(),
        details: env.local_details.as_ref(),
        host_arch: env.host_arch.as_deref(),
    };
    microvm_block_of(&probe, os)
}

/// What this machine's runtime doctor said: its ready backends, why the
/// others are not, and its architecture.
#[derive(Debug, Clone, Copy, Default)]
pub struct LocalProbe<'a> {
    /// Ready backends (none: not read yet).
    pub backends: Option<&'a [String]>,
    /// Why each other backend is not ready.
    pub details: Option<&'a std::collections::HashMap<String, String>>,
    /// `arm64`, `amd64`.
    pub host_arch: Option<&'a str>,
}

fn microvm_block_of(probe: &LocalProbe<'_>, os: SpaceOs) -> MicrovmBlock {
    if probe.backends.is_none() {
        return MicrovmBlock::Checking;
    }
    let detail = |b: &str| {
        probe
            .details
            .and_then(|d| d.get(b))
            .cloned()
            .unwrap_or_default()
    };
    MicrovmBlock::Why(match os {
        SpaceOs::Macos if arch_word(probe.host_arch) == Some("amd64") => {
            "needs a Mac with Apple silicon".into()
        }
        SpaceOs::Macos if detail("containerization").contains("another install") => {
            "needs Apple's container services, which another install holds".into()
        }
        SpaceOs::Macos => "needs macOS 26".into(),
        // Firecracker and the kernel install on the first create; only what
        // the host must have itself blocks a microVM here.
        SpaceOs::Linux => {
            let fc = detail("firecracker");
            if fc.is_empty() || fc.contains("/dev/kvm") {
                "needs Linux with KVM".into()
            } else if fc.contains("passt") {
                "needs passt: sudo apt-get install passt".into()
            } else {
                "needs the microVM tools: see cua runtime doctor".into()
            }
        }
        // A PC: the microVM is QEMU on the Windows Hypervisor Platform, and the
        // doctor says which piece is missing (the feature, QEMU, the guest init).
        SpaceOs::Windows => {
            let fc = detail("firecracker");
            if fc.is_empty() {
                "needs the Windows Hypervisor Platform: see cua runtime doctor".into()
            } else {
                fc
            }
        }
        _ => "needs a Mac or Linux with KVM".into(),
    })
}

/// Why `host` cannot run microVMs, as a phrase after "MicroVM".
fn host_microvm_why(host: &SpaceHost) -> String {
    match host.os.as_str() {
        _ if !host.online => format!("needs {} online", host.name),
        "macos" => format!("needs macOS 26 on {}", host.name),
        "linux" => format!("needs Linux with KVM on {}", host.name),
        _ => format!("is not offered by {}", host.name),
    }
}

/// Where the Space would run can boot `image` as a microVM: the runtimes
/// the Runtime menu offers besides Automatic (empty: the machine picks), or
/// why not.
fn microvm_support(
    state: &WizardState,
    env: &WizardEnv,
    os: SpaceOs,
) -> Result<Vec<Runtime>, MicrovmBlock> {
    if !microvm_capable(&container_of(state)) {
        return Err(MicrovmBlock::Why("runs Linux images only".into()));
    }
    let local = || match local_microvm_runtimes(env) {
        Some(r) if !r.is_empty() => Ok(r),
        _ => Err(local_microvm_block(env, os)),
    };
    match state.placement {
        Location::Local => local(),
        Location::Host => match selected_host(state, env) {
            Some(h) if h.online && host_runs_microvm(h) => Ok(vec![]),
            Some(h) => Err(MicrovmBlock::Why(host_microvm_why(h))),
            None => Err(MicrovmBlock::Why(
                "needs a machine that runs microVMs".into(),
            )),
        },
        Location::Auto => {
            if local().is_ok() || env.hosts.iter().any(|h| h.online && host_runs_microvm(h)) {
                Ok(vec![])
            } else {
                Err(MicrovmBlock::Why(
                    "needs one of your machines to run microVMs".into(),
                ))
            }
        }
        Location::Yours => Err(MicrovmBlock::Why(match selected_cloud(state, env) {
            Some(c) => format!("is not offered on {}", c.title),
            None => "is not offered in your cloud".into(),
        })),
    }
}

/// The container image of the chosen family (a microVM boots it): the
/// image itself, or the container variant of a VM image's family.
fn container_of(state: &WizardState) -> SandboxImage {
    let base = base_of(state);
    if base.variant == SpaceKind::Container {
        return image_of(state);
    }
    let family = family_of(&base).to_string();
    catalog()
        .images
        .iter()
        .find(|i| family_of(i) == family && i.variant == SpaceKind::Container)
        .cloned()
        .unwrap_or(base)
}

/// The Space is a microVM: asked for, and where it runs can boot one.
fn microvm_on(state: &WizardState, env: &WizardEnv, os: SpaceOs) -> bool {
    state.microvm
        && image_of(state).variant == SpaceKind::Container
        && microvm_support(state, env, os).is_ok()
}

/// Whether this machine runs microVMs, for Settings, Advanced, Runtimes:
/// New Space only greys MicroVM out, and the reason (or the runtime it
/// uses) is told here, where the runtimes are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MicrovmStatus {
    /// This machine's runtimes are not read yet.
    Checking,
    /// Ready, on these runtimes (in the order `auto` picks them).
    Ready(Vec<Runtime>),
    /// Why not, as a sentence ("Needs macOS 26.").
    Blocked(String),
}

/// [`MicrovmStatus`] of this machine (`os` is its system), from its
/// runtime doctor.
pub fn local_microvm_status(env: &WizardEnv, os: SpaceOs) -> MicrovmStatus {
    microvm_status_of(
        &LocalProbe {
            backends: env.local_backends.as_deref(),
            details: env.local_details.as_ref(),
            host_arch: env.host_arch.as_deref(),
        },
        os,
    )
}

/// [`local_microvm_status`] from the doctor's own answer.
pub fn microvm_status_of(probe: &LocalProbe<'_>, os: SpaceOs) -> MicrovmStatus {
    match microvm_runtimes_of(probe.backends) {
        Some(r) if !r.is_empty() => MicrovmStatus::Ready(r),
        _ => match microvm_block_of(probe, os) {
            MicrovmBlock::Checking => MicrovmStatus::Checking,
            b => MicrovmStatus::Blocked(b.detail()),
        },
    }
}

/// Can this Mac run `image` locally, given the ready backends?
pub fn local_runtime_ready(image: &SandboxImage, backends: &[String]) -> bool {
    image
        .local
        .as_ref()
        .is_some_and(|e| e.backends().iter().any(|b| backends.iter().any(|x| x == b)))
}

/// Why the image's local engine is not ready here, from
/// [`WizardEnv::local_details`]: the first detail of its backends, without
/// the doctor's setup plan and trailing period.
fn local_engine_detail(image: &SandboxImage, env: &WizardEnv) -> Option<String> {
    let engine = image.local.as_ref()?;
    // A provider's own line, without the doctor's "label (kind): " prefix.
    if let LocalEngine::External(n) = engine
        && let Some(d) = external_runtime_detail(n)
    {
        return Some(d.trim_end_matches('.').trim().to_string());
    }
    let details = env.local_details.as_ref()?;
    engine.backends().iter().find_map(|b| {
        let d = details.get(b)?;
        let d = d.split("; setup would:").next().unwrap_or(d).trim();
        let d = d.trim_end_matches('.').trim();
        (!d.is_empty()).then(|| d.to_string())
    })
}

/// What a Windows PC without QEMU is told (the same words as the daemon's
/// preflight, `cua_vmm::preflight::QEMU_MISSING_WINDOWS`).
const WINDOWS_QEMU_MISSING: &str = "Virtual computers on Windows need a free program called QEMU, \
    and it isn't installed on this PC. Install it from qemu.org (the Windows download), then try \
    again.";

/// This Mac can run `image` now: a local runtime answers, and one of the
/// image's engines is among the doctor's ready ones. While that list is not
/// known, every engine counts as ready except QEMU: the app never installs
/// it (a Windows PC has no way to), and a Windows VM's image is gigabytes
/// that would download only for the create to fail.
fn local_ready(image: &SandboxImage, env: &WizardEnv) -> bool {
    env.local_available
        && !lume_needs_apple_silicon(image, env)
        && match env.local_backends.as_ref() {
            Some(b) => local_runtime_ready(image, b),
            None => image.local != Some(LocalEngine::Qemu),
        }
}

/// A macOS VM (Lume) asked of a machine known not to have Apple silicon:
/// whatever the runtime list says, it can't run here.
fn lume_needs_apple_silicon(image: &SandboxImage, env: &WizardEnv) -> bool {
    image.local == Some(LocalEngine::Lume) && arch_word(env.host_arch.as_deref()) == Some("amd64")
}

/// Whether `image` has a build for this machine's architecture (an image that
/// lists none, or a machine whose architecture is unknown, passes).
fn has_build_for_host(image: &SandboxImage, env: &WizardEnv) -> bool {
    match arch_word(env.host_arch.as_deref()) {
        Some(a) => image.arch.is_empty() || image.arch.iter().any(|x| x == a),
        None => true,
    }
}

/// Windows on a Mac: only an image built on this computer (`windows:11`) with
/// a build for the Mac's architecture runs (ARM64 Windows 11 on Apple
/// silicon, hardware accelerated). The published Server image is x64 and a
/// Mac with Apple silicon could only emulate it.
fn windows_runs_on_this_mac(image: &SandboxImage, env: &WizardEnv) -> bool {
    image.os == SpaceOs::Windows
        && image.local_build.is_some()
        && arch_word(env.host_arch.as_deref()).is_some()
        && has_build_for_host(image, env)
}

/// The first machine of yours that can run `image` now (online, not at a
/// limit, the right OS).
fn usable_host<'a>(image: &SandboxImage, env: &'a WizardEnv) -> Option<&'a SpaceHost> {
    env.hosts.iter().find(|h| host_refusal(image, h).is_none())
}

/// Until the person picks where it runs: when This Mac cannot run the
/// image but one of your machines can, start there instead of on an error.
fn follow_to_host(state: &mut WizardState, env: &WizardEnv) {
    if state.picked || state.placement != Location::Local {
        return;
    }
    let image = image_of(state);
    if local_ready(&image, env) {
        return;
    }
    if let Some(h) = usable_host(&image, env) {
        state.placement = Location::Host;
        state.host = Some(h.id.clone());
    }
}

/// Switching to a built-in runtime, when the setting says to use only
/// this Mac's own and it is missing: the built-in Lume for macOS VMs
/// (`runtime.lume = system`), the built-in Linux runtime for containers
/// (`runtime.linux = system`). Otherwise cua sets up its built-in one by
/// itself on the first create that needs it.
fn runtime_switch(image: &SandboxImage, env: &WizardEnv) -> Option<RuntimeSwitch> {
    if local_ready(image, env) {
        return None;
    }
    if image.local == Some(LocalEngine::Container) {
        return (env.linux_source.as_deref() == Some("system")).then(|| RuntimeSwitch {
            setting: "runtime.linux".into(),
            value: "builtin".into(),
            label: "Use built-in runtime".into(),
            detail: "Cua sets up its own Linux runtime, a small VM that runs Spaces under \
                     gVisor (about 480 MB), the first time you create a Linux Space."
                .into(),
        });
    }
    if image.local != Some(LocalEngine::Lume) || env.lume_source.as_deref() != Some("system") {
        return None;
    }
    if env.host_arch.as_deref().is_some_and(|a| a != "arm64") {
        return None;
    }
    Some(RuntimeSwitch {
        setting: "runtime.lume".into(),
        value: "builtin".into(),
        label: "Use built-in Lume".into(),
        detail: "Cua sets up its own signed Lume (about 6 MB) the first time you create a \
                 macOS Space."
            .into(),
    })
}

/// The one line under "Run on" when nothing can run the Space here and
/// none of your computers is listed: how another Mac of yours joins (the
/// same words as the first run's "Add another computer").
pub const OTHER_MAC_HINT: &str =
    "To use another Mac, install Cua Spaces on it and sign in. It then shows up here.";

/// [`OTHER_MAC_HINT`] on Windows and Linux, where the other computer may be
/// any computer.
pub const OTHER_COMPUTER_HINT: &str =
    "To use another computer, install Cua Spaces on it and sign in. It then shows up here.";

/// The line under "Run on" naming how another machine joins, in the words
/// of the system the app runs on.
pub fn other_machine_hint(os: SpaceOs) -> &'static str {
    match os {
        SpaceOs::Macos => OTHER_MAC_HINT,
        _ => OTHER_COMPUTER_HINT,
    }
}

/// `host:port` or `http(s)://host:port`: a shape check only.
pub fn looks_like_address(value: &str) -> bool {
    let v = value.trim();
    if v.is_empty() || v.chars().any(char::is_whitespace) {
        return false;
    }
    let v = v
        .strip_prefix("http://")
        .or_else(|| v.strip_prefix("https://"))
        .unwrap_or(v);
    let v = v.strip_suffix('/').unwrap_or(v);
    let (host, port) = if let Some(rest) = v.strip_prefix('[') {
        let Some(end) = rest.find(']') else {
            return false;
        };
        let inner = &rest[..end];
        if inner.is_empty() || !inner.bytes().all(|b| b.is_ascii_hexdigit() || b == b':') {
            return false;
        }
        (None, &rest[end + 1..])
    } else {
        match v.find(':') {
            Some(i) => (Some(&v[..i]), &v[i..]),
            None => (Some(v), ""),
        }
    };
    if let Some(host) = host
        && (host.is_empty()
            || !host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-'))
    {
        return false;
    }
    if port.is_empty() {
        return true;
    }
    let Some(digits) = port.strip_prefix(':') else {
        return false;
    };
    (1..=5).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
}

/// Apple's macOS license: at most two macOS VMs run on a Mac at once
/// (Apple Virtualization enforces it when the VM boots).
pub const MACOS_VMS_PER_MAC: u32 = 2;

/// Why a macOS Space can't be created on this Mac now, before its 22 GB
/// download: `spaces_busy` of its macOS Spaces run or are being created, or
/// the host says `vms_running` macOS VMs run here (Lume's, Spaces or not:
/// the license counts every one). `None` when there is room. The New Space
/// wizard shows it as an alert and keeps Continue and Create off.
pub fn macos_limit_text(spaces_busy: u32, vms_running: Option<u32>) -> Option<String> {
    let limit = "the most Apple's macOS license allows at once. Stop one, then create this one.";
    if spaces_busy >= MACOS_VMS_PER_MAC {
        return Some(format!(
            "This Mac is already running {spaces_busy} macOS Spaces, {limit}"
        ));
    }
    let vms = vms_running.unwrap_or(0);
    (vms >= MACOS_VMS_PER_MAC)
        .then(|| format!("This Mac is already running {vms} macOS virtual machines, {limit}"))
}

/// The SDK's handshake errors in words a person can act on (the raw detail
/// stays in parentheses for support).
pub fn friendly_add_error(raw: &str) -> String {
    let l = raw.to_lowercase();
    if [
        "unauthenticated",
        "invalid bearer token",
        "permission denied",
    ]
    .iter()
    .any(|k| l.contains(k))
    {
        return format!(
            "This Space didn\u{2019}t accept the access token. Add it again. (CUA_ENV_TOKEN: {raw})"
        );
    }
    if [
        "connection refused",
        "not available",
        "unreachable",
        "timed out",
        "dns",
    ]
    .iter()
    .any(|k| l.contains(k))
    {
        return format!("Could not reach cua-spacesd at that address. ({raw})");
    }
    raw.to_string()
}

/// DNS-label rule for Space names.
pub fn valid_space_name(name: &str) -> bool {
    let b = name.as_bytes();
    let ok = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    !b.is_empty() && ok(b[0]) && ok(b[b.len() - 1]) && b.iter().all(|&c| ok(c) || c == b'-')
}

fn default_cpus(image: &SandboxImage) -> u32 {
    if image.os == SpaceOs::Linux { 2 } else { 4 }
}

fn default_memory_gb(image: &SandboxImage) -> u32 {
    if image.os == SpaceOs::Linux { 4 } else { 8 }
}

/// Step titles.
pub const STEPS: [&str; 4] = ["System", "Resources", "Options", "Summary"];
/// Memory slider bounds, GB (local).
pub const MEMORY_GB_RANGE: (u32, u32) = (2, 16);
/// vCPU slider bounds on a machine of yours or in your cloud: the everyday
/// range.
pub const REMOTE_CPU_RANGE: (u32, u32) = (1, 8);
/// Memory slider bounds there, GB: the everyday range (1-32 GB); desktops
/// start at 2.
pub const REMOTE_MEMORY_GB_RANGE: (u32, u32) = (2, 32);
/// The sliders' bounds where the Space runs: `(cpus, memory GB)`.
fn size_ranges(placement: Location, env: &WizardEnv) -> ((u32, u32), (u32, u32)) {
    match placement {
        // A machine of yours: the everyday range (its own size is not known
        // here; it refuses what it cannot run).
        Location::Yours | Location::Host | Location::Auto => {
            (REMOTE_CPU_RANGE, REMOTE_MEMORY_GB_RANGE)
        }
        Location::Local => ((1, env.max_cpus.max(1)), MEMORY_GB_RANGE),
    }
}

/// The size the Space gets: the chosen one, within where it runs.
fn effective_size(state: &WizardState, env: &WizardEnv) -> (u32, u32) {
    let ((c0, c1), (m0, m1)) = size_ranges(state.placement, env);
    (state.cpus.clamp(c0, c1), state.memory_gb.clamp(m0, m1))
}

/// What the shell knows about this machine and account.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WizardEnv {
    /// Where "Run on" starts (Settings, `cua config set default.on`).
    pub default_location: Location,
    /// A local container backend or Lume exists.
    pub local_available: bool,
    /// Why local is unavailable.
    #[serde(default)]
    pub local_reason: Option<String>,
    /// Ready local backends, when known.
    #[serde(default)]
    pub local_backends: Option<Vec<String>>,
    /// Why each local backend that is not ready is not (the runtime
    /// doctor's detail, by backend name), when known: the wizard names the
    /// reason instead of only "This Mac cannot run container Spaces."
    #[serde(default)]
    pub local_details: Option<std::collections::HashMap<String, String>>,
    /// Upper bound for the CPU slider.
    pub max_cpus: u32,
    /// This machine's architecture (`arm64`, `amd64`), when known.
    #[serde(default)]
    pub host_arch: Option<String>,
    /// Which Lume macOS Spaces run on (`runtime.lume`: `auto`, `builtin`,
    /// `system`), when known.
    #[serde(default)]
    pub lume_source: Option<String>,
    /// Which engine local Linux Spaces run on (`runtime.linux`: `auto`,
    /// `builtin`, `system`), when known (a Mac).
    #[serde(default)]
    pub linux_source: Option<String>,
    /// Free space and pulled images here (the SDK's `Local.storage()`),
    /// when known.
    #[serde(default)]
    pub storage: Option<LocalStorage>,
    /// The user's connected clouds (`cloud_status`), for "Your cloud"
    /// ([`offered_clouds`]).
    #[serde(default)]
    pub clouds: Vec<ConnectedCloud>,
    /// The user's machines that provide Spaces (`Spaces.hosts()`).
    #[serde(default)]
    pub hosts: Vec<SpaceHost>,
    /// Settings, Experiments (the daemon-enforced switches the wizard reads).
    #[serde(default)]
    pub experiments: crate::experiments::Experiments,
    /// The GPU option of each runtime that has one (the SDK's
    /// `gpu_support`), when known. A runtime not listed has none: the
    /// Resources step shows no GPU row for it.
    #[serde(default)]
    pub gpus: Option<Vec<GpuChoice>>,
    /// Picks the name an unnamed Space gets ([`generated_space_name`]);
    /// `None`: this process's own randomness. A core without randomness
    /// (the wasm build) is given one; tests give a fixed one.
    #[serde(default)]
    pub name_seed: Option<u64>,
}

/// A runtime's GPU option, as the wizard offers it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuChoice {
    /// `lume`, `qemu`, `container`, `gvisor`, `cloud`.
    pub runtime: String,
    /// What the create passes as `gpu` (`paravirtual`).
    pub id: String,
    /// "GPU acceleration".
    pub label: String,
    /// Shown as "(Experimental)".
    pub experimental: bool,
    /// Works on this machine now.
    pub supported: bool,
    /// Why not, one line.
    #[serde(default)]
    pub reason: Option<String>,
    /// The page "Learn more" opens.
    #[serde(default)]
    pub learn_more: Option<String>,
}

/// The Resources step's GPU row: a checkbox, "(Experimental)", and a small
/// "Learn more"; disabled with the reason where this machine cannot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuRow {
    /// "GPU acceleration (Experimental)".
    pub label: String,
    /// Checked.
    pub on: bool,
    /// It can be checked here.
    pub enabled: bool,
    /// Why not, one line (a disabled row).
    pub reason: Option<String>,
    /// "Learn more".
    pub learn_more_label: String,
    /// The page it opens.
    pub learn_more_url: Option<String>,
}

/// Space on the volume a local engine writes to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageVolume {
    /// Bytes available.
    pub available_bytes: u64,
    /// Volume size in bytes.
    pub total_bytes: u64,
    /// `Macintosh HD`, `Colima`, `Docker Desktop`.
    pub name: String,
}

/// Where local Spaces are written and what is already pulled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalStorage {
    /// Bytes the SDK keeps free on a volume (a create that would leave
    /// less fails).
    pub reserve_bytes: u64,
    /// Lume's VM storage (macOS).
    pub lume: Option<StorageVolume>,
    /// The cua home (QEMU disks and the image cache).
    pub qemu: Option<StorageVolume>,
    /// The container engine's data disk.
    pub container: Option<StorageVolume>,
    /// Catalog refs already pulled here.
    pub pulled: Vec<String>,
    #[serde(default)]
    pub linux_runtime_download_bytes: u64,
}

/// Create or connect by address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WizardMode {
    /// The four steps.
    Create,
    /// Connect by address.
    Address,
}

/// The "Connect by address" form.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddressForm {
    /// `host:port`.
    pub url: String,
    /// spacesd token.
    pub token: String,
    /// Optional name.
    pub name: String,
    /// The handshake is running.
    pub busy: bool,
    /// The last error, in words.
    pub error: Option<String>,
}

impl std::fmt::Debug for AddressForm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AddressForm")
            .field("url", &self.url)
            .field("token", &"<redacted>")
            .field("name", &self.name)
            .field("busy", &self.busy)
            .field("error", &self.error)
            .finish()
    }
}

/// The wizard's state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WizardState {
    /// Create or address.
    pub mode: WizardMode,
    /// 0..=3.
    pub step: u32,
    /// Where it runs.
    pub placement: Location,
    /// The person chose a placement (the default no longer follows Settings).
    pub picked: bool,
    /// The preset the Space is based on (its OS, kind and engines). With a
    /// custom ref typed, the Space runs that ref the same way.
    pub image_ref: String,
    /// The image field as typed: a preset's ref or any other reference.
    #[serde(default)]
    pub image_text: String,
    /// The suggestion list is open.
    #[serde(default)]
    pub suggest_open: bool,
    /// The list filters by the text (typing); opening it shows every preset.
    #[serde(default)]
    pub suggest_filter: bool,
    /// The highlighted row (keyboard), over the visible rows in order.
    #[serde(default)]
    pub suggest_index: Option<u32>,
    /// vCPUs as chosen (the view keeps them within where it runs).
    pub cpus: u32,
    /// Memory GB as chosen (the view keeps it within where it runs).
    pub memory_gb: u32,
    /// Disk GB as chosen (local VMs that can grow); `None`: the image's.
    #[serde(default)]
    pub disk_gb: Option<u32>,
    /// Name as typed.
    pub name: String,
    /// Open the desktop when ready.
    pub open_when_ready: bool,
    /// Advanced shown.
    pub advanced: bool,
    /// Runtime as chosen (the effective one is in the view).
    pub runtime_choice: Runtime,
    /// MicroVM is chosen as the kind: the container image booted with its
    /// own kernel, where the machine can (else it is a container).
    #[serde(default)]
    pub microvm: bool,
    /// The connected cloud chosen for "Your cloud" (`aws`); `None`: the
    /// default one.
    #[serde(default)]
    pub cloud: Option<String>,
    /// The machine chosen for `Location::Host` ([`SpaceHost::id`]).
    #[serde(default)]
    pub host: Option<String>,
    /// The GPU box is checked (it applies where the effective runtime
    /// offers a GPU).
    #[serde(default)]
    pub gpu: bool,
    /// The address form.
    pub address: AddressForm,
    /// The name the Space gets when Name is left empty
    /// ([`generated_space_name`], chosen when the wizard opens).
    #[serde(default)]
    pub generated_name: String,
    /// A slider's value being typed (its number was clicked).
    #[serde(default)]
    pub resource_edit: Option<ResourceEdit>,
}

/// A Resources slider whose value can be typed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResourceField {
    /// CPU cores.
    Cpus,
    /// Memory, GB.
    Memory,
    /// Disk, GB.
    Disk,
}

impl ResourceField {
    /// The field id ([`WizardField::id`]).
    pub fn id(self) -> &'static str {
        match self {
            ResourceField::Cpus => "cpus",
            ResourceField::Memory => "memory",
            ResourceField::Disk => "disk",
        }
    }
}

/// A slider's value as typed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceEdit {
    /// Which slider.
    pub field: ResourceField,
    /// The text as typed.
    pub text: String,
}

/// The name an unnamed Space gets: a friendly `adjective-animal`
/// (`cua_spaces_contract::names`), the form the SDK gives one it names
/// itself. The wizard picks it when it opens, shows it, and creates the
/// Space with it.
pub fn generated_space_name(seed: Option<u64>) -> String {
    match seed {
        Some(s) => cua_spaces_contract::names::pet_name_seeded(s, |_| false),
        None => cua_spaces_contract::names::pet_name(|_| false),
    }
}

/// An input to the wizard. `Debug` never prints the token.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum WizardAction {
    /// The configured default location arrived (ignored once picked).
    SyncDefault {
        /// Location.
        location: Location,
    },
    /// An OS tile.
    ChooseOs {
        /// OS.
        os: SpaceOs,
    },
    /// A preset picked from the suggestions (fills the field).
    ChooseImage {
        /// Image ref.
        #[serde(rename = "ref")]
        image_ref: String,
    },
    /// The image field changed (typing): filters the suggestions; a preset's
    /// ref selects it, anything else is used as typed.
    SetImageText {
        /// Text.
        text: String,
    },
    /// Show every preset (the field's menu button, or focus).
    OpenImageSuggestions,
    /// Up (-1) or Down (+1) in the suggestions; opens them when closed.
    MoveImageSuggestion {
        /// Rows to move.
        delta: i32,
    },
    /// Return: picks the highlighted preset, or keeps the typed text.
    PickImageSuggestion,
    /// Escape, or the field lost focus.
    DismissImageSuggestions,
    /// A "Run on" tile.
    SetPlacement {
        /// Location.
        placement: Location,
    },
    /// A connected cloud: creates there.
    ChooseCloud {
        /// The provider's word (`aws`).
        cloud: String,
    },
    /// An entry of the "Run on" menu ([`PlacementOption::id`]): `local`,
    /// `cloud`, `host:<machine>` or a connected cloud's word. A disabled
    /// entry (offline, at its limit) is ignored.
    ChoosePlacement {
        /// The entry's id.
        on: String,
    },
    /// Show or hide Advanced.
    ToggleAdvanced,
    /// A kind tile (switches to the family's image of that kind).
    ChooseKind {
        /// Kind.
        kind: SpaceKind,
    },
    /// The runtime menu.
    SetRuntime {
        /// Runtime.
        runtime: Runtime,
    },
    /// CPU slider.
    SetCpus {
        /// Cores.
        cpus: u32,
    },
    /// Memory slider.
    SetMemory {
        /// GB.
        #[serde(rename = "memoryGb")]
        memory_gb: u32,
    },
    /// Disk slider (VMs whose disk can grow).
    SetDisk {
        /// GB.
        #[serde(rename = "diskGb")]
        disk_gb: u32,
    },
    /// The disk slider's Reset: back to the image's own disk.
    ResetDisk,
    /// A slider's number clicked: its value can be typed.
    EditResource {
        /// Which slider.
        field: ResourceField,
    },
    /// The typed value's text.
    SetResourceText {
        /// Text.
        text: String,
    },
    /// Return (or leaving the field): the typed value is used when it is
    /// within the slider's limits; otherwise the field stays with why.
    CommitResource,
    /// Escape: the slider's value stays.
    CancelResource,
    /// The GPU checkbox.
    SetGpu {
        /// Checked.
        on: bool,
    },
    /// Name field.
    SetName {
        /// Text.
        name: String,
    },
    /// "Open when ready".
    SetOpenWhenReady {
        /// On.
        on: bool,
    },
    /// Continue.
    Next,
    /// Back.
    Back,
    /// "Connect by address..."
    ShowAddress,
    /// Back to create.
    HideAddress,
    /// Address field.
    SetAddress {
        /// Text.
        url: String,
    },
    /// Token field.
    SetToken {
        /// Text.
        token: String,
    },
    /// Address name field.
    SetAddressName {
        /// Text.
        name: String,
    },
    /// "Add Space" pressed (the shell runs the handshake when the view's
    /// `address.canSubmit` was true).
    SubmitAddress,
    /// The handshake failed with this raw error.
    AddressFailed {
        /// Raw error.
        error: String,
    },
}

/// `location`, or this Mac when no cloud of the user's is offered
/// ([`offered_clouds`]) or it names no machine (a default is never one of
/// your machines).
impl std::fmt::Debug for WizardAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SetToken { .. } => f
                .debug_struct("SetToken")
                .field("token", &"<redacted>")
                .finish(),
            other => match serde_json::to_string(other) {
                Ok(json) => f.write_str(&json),
                Err(_) => f.write_str("WizardAction"),
            },
        }
    }
}

fn offered_location(location: Location, env: &WizardEnv) -> Location {
    match location {
        Location::Yours if offered_clouds(env).is_empty() => Location::Local,
        Location::Host | Location::Auto => Location::Local,
        l => l,
    }
}

/// The first state.
pub fn initial(env: &WizardEnv) -> WizardState {
    let first = catalog()
        .images
        .first()
        .cloned()
        .expect("at least one published image");
    let mut state = WizardState {
        mode: WizardMode::Create,
        step: 0,
        placement: offered_location(env.default_location, env),
        picked: false,
        cpus: default_cpus(&first),
        memory_gb: default_memory_gb(&first),
        disk_gb: None,
        image_text: first.image_ref.clone(),
        image_ref: first.image_ref,
        suggest_open: false,
        suggest_filter: false,
        suggest_index: None,
        name: String::new(),
        open_when_ready: true,
        advanced: false,
        runtime_choice: Runtime::Auto,
        microvm: false,
        cloud: None,
        host: None,
        gpu: false,
        address: AddressForm::default(),
        generated_name: generated_space_name(env.name_seed),
        resource_edit: None,
    };
    follow_to_host(&mut state, env);
    state
}

/// The preset the Space is based on.
fn base_of(state: &WizardState) -> SandboxImage {
    find_image(&state.image_ref)
        .or_else(|| catalog().images.first().cloned())
        .expect("at least one published image")
}

/// A typed ref that is not a preset.
fn custom_ref(state: &WizardState) -> Option<&str> {
    let t = state.image_text.trim();
    (find_image(t).is_none()).then_some(t)
}

/// The image the Space runs: the preset, or the typed ref run like it.
fn image_of(state: &WizardState) -> SandboxImage {
    let base = base_of(state);
    match custom_ref(state) {
        Some(r) => SandboxImage {
            image_ref: r.to_string(),
            group: "custom".into(),
            name: r.to_string(),
            summary: String::new(),
            tier: None,
            published: false,
            local_build: None,
            distro: None,
            arch: vec![],
            sizes: None,
            gpu: true,
            ..base
        },
        None => base,
    }
}

/// The OS whose tile is pressed: the preset's, until a custom ref is typed
/// (typing leaves the presets, so no OS is chosen).
fn selected_os(state: &WizardState) -> Option<SpaceOs> {
    custom_ref(state).is_none().then(|| base_of(state).os)
}

/// The suggestion rows as shown, in order. Typing filters every preset by
/// the text; otherwise the list shows the selected OS's presets (all of
/// them when a custom ref is in the field).
fn suggestion_rows(state: &WizardState) -> Vec<(String, SandboxImage)> {
    let (query, os) = if state.suggest_filter {
        (state.image_text.as_str(), None)
    } else {
        ("", selected_os(state))
    };
    image_suggestions(query)
        .into_iter()
        .flat_map(|g| {
            let label = g.label;
            g.images.into_iter().map(move |i| (label.clone(), i))
        })
        .filter(|(_, i)| os.is_none_or(|os| i.os == os))
        .collect()
}

fn open_suggestions(state: &mut WizardState) {
    state.suggest_open = true;
    state.suggest_filter = false;
    // Like a native combo box: the current preset starts highlighted.
    state.suggest_index = if custom_ref(state).is_some() {
        None
    } else {
        suggestion_rows(state)
            .iter()
            .position(|(_, i)| i.image_ref == state.image_ref)
            .map(|i| i as u32)
    };
}

fn close_suggestions(state: &mut WizardState) {
    state.suggest_open = false;
    state.suggest_filter = false;
    state.suggest_index = None;
}

/// Picks a preset: the field shows its ref.
fn choose_image(state: &mut WizardState, image_ref: &str) {
    if find_image(image_ref).is_some() {
        state.image_text = image_ref.to_string();
    }
    rebase(state, image_ref);
}

/// Makes `image_ref` the preset the Space is based on (the field keeps its
/// text, so a custom ref stays).
fn rebase(state: &mut WizardState, image_ref: &str) {
    let Some(next) = find_image(image_ref) else {
        return;
    };
    state.image_ref = next.image_ref.clone();
    state.cpus = default_cpus(&next);
    state.memory_gb = default_memory_gb(&next);
    state.disk_gb = None;
    // Follow the image to where it can run (the choice when possible).
    if !can_place(&next, state.placement) && can_place(&next, Location::Local) {
        state.placement = Location::Local;
        state.picked = true;
    }
}

/// Advances the wizard. `env` decides whether Continue is allowed.
pub fn reduce(state: &WizardState, action: &WizardAction, env: &WizardEnv) -> WizardState {
    reduce_on(state, action, env, SpaceOs::Macos)
}

/// [`reduce`] in a shell on `os`. Continue is allowed by the view the person
/// sees ([`view_on`]), so the shell must name its system here too: judged as
/// a Mac, an image built for a Mac's processor looks refused and Continue
/// silently did nothing on a Windows PC.
pub fn reduce_on(
    state: &WizardState,
    action: &WizardAction,
    env: &WizardEnv,
    os: SpaceOs,
) -> WizardState {
    let mut s = state.clone();
    match action {
        WizardAction::SyncDefault { location } => {
            if !s.picked {
                s.placement = offered_location(*location, env);
            }
        }
        WizardAction::ChooseOs { os } => {
            s.microvm = false;
            let images = &catalog().images;
            // Of the system's images, the first this machine has a build for
            // (Windows 11 on an Apple silicon Mac, not the x64 Server image).
            let first = images
                .iter()
                .find(|i| i.os == *os && can_place(i, s.placement) && has_build_for_host(i, env))
                .or_else(|| {
                    images
                        .iter()
                        .find(|i| i.os == *os && can_place(i, s.placement))
                })
                .or_else(|| images.iter().find(|i| i.os == *os))
                .map(|i| i.image_ref.clone());
            if let Some(r) = first {
                choose_image(&mut s, &r);
            }
            follow_to_host(&mut s, env);
        }
        WizardAction::ChooseImage { image_ref } => {
            choose_image(&mut s, image_ref);
            close_suggestions(&mut s);
            follow_to_host(&mut s, env);
        }
        // The same text is no edit (a field echoing its value on focus).
        WizardAction::SetImageText { text } if *text == s.image_text => {}
        WizardAction::SetImageText { text } => {
            s.image_text = text.clone();
            s.suggest_open = true;
            s.suggest_filter = true;
            s.suggest_index = None;
            if find_image(text.trim()).is_some() {
                rebase(&mut s, text.trim());
            }
        }
        WizardAction::OpenImageSuggestions => open_suggestions(&mut s),
        WizardAction::MoveImageSuggestion { delta } => {
            if !s.suggest_open {
                open_suggestions(&mut s);
            } else {
                let n = suggestion_rows(&s).len() as i64;
                if n > 0 {
                    let d = i64::from(*delta);
                    let next = match s.suggest_index {
                        None if d >= 0 => 0,
                        None => n - 1,
                        Some(i) => (i64::from(i) + d).clamp(0, n - 1),
                    };
                    s.suggest_index = Some(next as u32);
                }
            }
        }
        WizardAction::PickImageSuggestion => {
            let rows = suggestion_rows(&s);
            if s.suggest_open
                && let Some((_, image)) = s.suggest_index.and_then(|i| rows.get(i as usize))
            {
                choose_image(&mut s, &image.image_ref.clone());
            }
            close_suggestions(&mut s);
        }
        WizardAction::DismissImageSuggestions => close_suggestions(&mut s),
        WizardAction::SetPlacement { placement } => {
            let image = image_of(&s);
            let open = match placement {
                Location::Yours => !offered_clouds(env).is_empty(),
                Location::Host => selected_host(&s, env).is_some(),
                Location::Auto => !env.hosts.is_empty(),
                _ => true,
            };
            if open && can_place(&image, *placement) {
                s.placement = *placement;
                s.picked = true;
            }
        }
        WizardAction::ChooseCloud { cloud } => {
            if offered_clouds(env).iter().any(|c| &c.name == cloud) {
                s.cloud = Some(cloud.clone());
                s.placement = Location::Yours;
                s.picked = true;
            }
        }
        WizardAction::ChoosePlacement { on } => {
            let chosen = placement_options(&s, env)
                .into_iter()
                .any(|o| o.id == *on && o.enabled);
            if chosen {
                s.picked = true;
                if let Some(id) = on.strip_prefix("host:") {
                    s.placement = Location::Host;
                    s.host = Some(id.to_string());
                } else if on == "local" {
                    s.placement = Location::Local;
                } else if on == "auto" {
                    s.placement = Location::Auto;
                } else {
                    s.placement = Location::Yours;
                    s.cloud = Some(on.clone());
                }
            }
        }
        WizardAction::ToggleAdvanced => s.advanced = !s.advanced,
        // A microVM boots the family's container image, where the machine
        // can (the tile is greyed out otherwise).
        WizardAction::ChooseKind {
            kind: SpaceKind::Microvm,
        } => {
            let mut next = s.clone();
            next.microvm = true;
            let container = container_of(&next);
            if microvm_support(&next, env, SpaceOs::Macos).is_ok() {
                if container.image_ref != base_of(&next).image_ref {
                    if custom_ref(&next).is_some() {
                        rebase(&mut next, &container.image_ref);
                    } else {
                        choose_image(&mut next, &container.image_ref);
                    }
                }
                s = next;
            }
        }
        WizardAction::ChooseKind { kind } => {
            s.microvm = false;
            let image = base_of(&s);
            if let Some(o) = kind_options(&image, s.placement)
                .into_iter()
                .find(|o| o.kind == *kind)
            {
                if custom_ref(&s).is_some() {
                    rebase(&mut s, &o.image.image_ref);
                } else {
                    choose_image(&mut s, &o.image.image_ref);
                }
            }
        }
        WizardAction::SetRuntime { runtime } => s.runtime_choice = runtime.clone(),
        WizardAction::SetCpus { cpus } => {
            let ((lo, hi), _) = size_ranges(s.placement, env);
            s.cpus = (*cpus).clamp(lo, hi);
        }
        WizardAction::SetMemory { memory_gb } => {
            let (_, (lo, hi)) = size_ranges(s.placement, env);
            s.memory_gb = (*memory_gb).clamp(lo, hi);
        }
        WizardAction::SetDisk { disk_gb } => {
            if let Some((min, max)) = disk_bounds(&image_of(&s), env) {
                s.disk_gb = Some((*disk_gb).clamp(min, max));
            }
        }
        WizardAction::ResetDisk => s.disk_gb = None,
        WizardAction::EditResource { field } => {
            if let Some((value, _, _)) = resource_now(&s, env, *field) {
                s.resource_edit = Some(ResourceEdit {
                    field: *field,
                    text: value.to_string(),
                });
            }
        }
        WizardAction::SetResourceText { text } => {
            if let Some(e) = s.resource_edit.as_mut() {
                e.text = text.clone();
            }
        }
        WizardAction::CommitResource => commit_resource(&mut s, env),
        WizardAction::CancelResource => s.resource_edit = None,
        WizardAction::SetGpu { on } => s.gpu = *on,
        WizardAction::SetName { name } => s.name = name.clone(),
        WizardAction::SetOpenWhenReady { on } => s.open_when_ready = *on,
        WizardAction::Next => {
            // A typed value is used first (one that breaks the limits
            // keeps the step, with why).
            commit_resource(&mut s, env);
            if s.step < 3 && view_on(&s, env, os).can_continue {
                s.step += 1;
            }
        }
        WizardAction::Back => {
            s.resource_edit = None;
            s.step = s.step.saturating_sub(1);
        }
        WizardAction::ShowAddress => s.mode = WizardMode::Address,
        WizardAction::HideAddress => s.mode = WizardMode::Create,
        WizardAction::SetAddress { url } => s.address.url = url.clone(),
        WizardAction::SetToken { token } => s.address.token = token.clone(),
        WizardAction::SetAddressName { name } => s.address.name = name.clone(),
        WizardAction::SubmitAddress => {
            if looks_like_address(&s.address.url) && !s.address.busy {
                s.address.busy = true;
                s.address.error = None;
            }
        }
        WizardAction::AddressFailed { error } => {
            s.address.busy = false;
            s.address.error = Some(friendly_add_error(error));
        }
    }
    s
}

/// A slider's value and limits now: `(value, min, max)`; `None` when it
/// does not show.
fn resource_now(s: &WizardState, env: &WizardEnv, field: ResourceField) -> Option<(u32, u32, u32)> {
    let eff = effective(s, env);
    let ((c0, c1), (m0, m1)) = size_ranges(eff.placement, env);
    let (cpus, memory_gb) = effective_size(&eff, env);
    match field {
        ResourceField::Cpus => Some((cpus, c0, c1)),
        ResourceField::Memory => Some((memory_gb, m0, m1)),
        ResourceField::Disk => {
            if eff.placement != Location::Local {
                return None;
            }
            let (min, max) = disk_bounds(&image_of(&eff), env)?;
            Some((eff.disk_gb.unwrap_or(min).clamp(min, max), min, max))
        }
    }
}

/// The typed text as a number: digits, with an optional unit
/// (`8`, `8 GB`, `4 cores`).
fn typed_number(text: &str) -> Option<u32> {
    let t = text.trim().to_ascii_lowercase();
    let digits = ["cores", "core", "gb", "g"]
        .iter()
        .find_map(|u| t.strip_suffix(u))
        .unwrap_or(&t)
        .trim();
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// The typed value, or why it cannot be used: the slider's own limits
/// (its min and max, the disk the image needs and the room on the volume).
fn typed_value(s: &WizardState, env: &WizardEnv, edit: &ResourceEdit) -> Result<u32, String> {
    let Some((_, min, max)) = resource_now(s, env, edit.field) else {
        return Err(String::new());
    };
    let n = typed_number(&edit.text).ok_or_else(|| "Enter a whole number.".to_string())?;
    if (min..=max).contains(&n) {
        return Ok(n);
    }
    Err(match edit.field {
        ResourceField::Cpus => format!("Choose {min} to {max} cores."),
        ResourceField::Memory => format!("Choose {min} to {max} GB."),
        ResourceField::Disk if n < min => {
            format!("A VM disk cannot shrink below the image's {min} GB.")
        }
        ResourceField::Disk => match volume_of(&image_of(&effective(s, env)), env) {
            Some(v) if max < MAX_DISK_GB => format!("{} has room for up to {max} GB.", v.name),
            _ => format!("Choose {min} to {max} GB."),
        },
    })
}

/// Uses the typed value when it is within the limits (and closes the
/// field); leaves the field open otherwise.
fn commit_resource(s: &mut WizardState, env: &WizardEnv) {
    let Some(edit) = s.resource_edit.clone() else {
        return;
    };
    if resource_now(s, env, edit.field).is_none() {
        s.resource_edit = None;
        return;
    }
    if let Ok(n) = typed_value(s, env, &edit) {
        match edit.field {
            ResourceField::Cpus => s.cpus = n,
            ResourceField::Memory => s.memory_gb = n,
            ResourceField::Disk => s.disk_gb = Some(n),
        }
        s.resource_edit = None;
    }
}

/// How far along a step is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StepState {
    /// Done.
    Done,
    /// Current.
    Current,
    /// Not reached.
    Todo,
}

/// One step of the step list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepView {
    /// Title.
    pub label: String,
    /// State.
    pub state: StepState,
}

/// A selectable tile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tile {
    /// Stable id (`linux`, `cloud`, `vm`, ...).
    pub id: String,
    /// Title.
    pub title: String,
    /// Tooltip.
    pub detail: String,
    /// Selected.
    pub pressed: bool,
    /// Enabled.
    pub enabled: bool,
}

/// A menu entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MenuOption {
    /// Value.
    pub value: String,
    /// Title.
    pub label: String,
}

/// What `Create Space` sends: one `create_space` call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatePlan {
    /// Where.
    pub placement: Location,
    /// For "Your cloud": the connected cloud's word (`aws`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud: Option<String>,
    /// For one of your machines: its id (`on="host:<id>"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// The image (its variant is the kind, unless [`Self::kind`] says).
    pub image: SandboxImage,
    /// The kind when it is not the image's variant: a microVM boots a
    /// container image.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<SpaceKind>,
    /// Engine (`auto` unless chosen).
    pub runtime: Runtime,
    /// Name, when given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// vCPUs (local and remote).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<u32>,
    /// Memory MB (local and remote).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<u32>,
    /// Local VMs only: grow the disk to this many GB (larger than the
    /// image's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_gb: Option<u32>,
    /// Open the desktop when ready.
    pub open_when_ready: bool,
    /// Open the desktop once created: asked for and the image streams.
    #[serde(default)]
    pub open_desktop: bool,
    /// A GPU option of the runtime (`paravirtual`), when checked and
    /// offered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu: Option<String>,
}

/// The notice while a plan is being created.
pub fn creating_text(plan: &CreatePlan) -> String {
    format!(
        "Creating {}. It appears in the list when it is ready.",
        plan.name.as_deref().unwrap_or(&plan.image.name)
    )
}

/// The notice when `create_space` failed with `error`: the cause in plain
/// words when it is a known one ([`crate::spaces::creating::failure_text`]).
pub fn create_failed_text(error: &str) -> String {
    create_failed_text_on(error, None, None)
}

/// [`create_failed_text`] for a create that ran on `provider`, on the
/// machine named `host_name` when it is one of yours: a failure about the
/// Mac that runs the Space names it, not this Mac.
pub fn create_failed_text_on(
    error: &str,
    provider: Option<crate::model::SpaceProvider>,
    host_name: Option<&str>,
) -> String {
    format!(
        "Could not create the Space: {}",
        crate::spaces::creating::failure_text_on(error, None, provider, host_name, false)
    )
}

/// The SDK arguments of a plan (`create_space`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateSpaceArgs {
    /// Image ref.
    pub image: String,
    /// The SDK's `on`: `local`, `cloud`, `auto`, `host:<machine>`, or a
    /// connected cloud's word (`aws`, `gcp`, `hetzner`, `modal`).
    pub on: String,
    /// `container` / `vm` / `microvm`.
    pub kind: SpaceKind,
    /// Engine.
    pub runtime: Runtime,
    /// Name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// vCPUs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<u32>,
    /// Memory MB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<u32>,
    /// Disk GB (local VMs; the image's size when unset).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_gb: Option<u32>,
    /// Runs cua-spacesd.
    pub spacesd: bool,
    /// A GPU option of the runtime (`paravirtual`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu: Option<String>,
}

/// The SDK call a plan makes.
pub fn create_args(plan: &CreatePlan) -> CreateSpaceArgs {
    let local = plan.placement == Location::Local;
    CreateSpaceArgs {
        image: plan.image.image_ref.clone(),
        on: match plan.placement {
            Location::Yours => plan.cloud.clone().unwrap_or_default(),
            Location::Host => format!("host:{}", plan.host.as_deref().unwrap_or_default()),
            p => p.as_str().to_string(),
        },
        kind: plan.kind.unwrap_or(plan.image.variant),
        runtime: plan.runtime.clone(),
        name: plan.name.clone(),
        cpus: plan.cpus,
        memory_mb: plan.memory_mb,
        disk_gb: if local { plan.disk_gb } else { None },
        spacesd: plan.image.spacesd,
        gpu: plan.gpu.clone(),
    }
}

/// The runtime whose GPU option applies: the local engine of `image` (a
/// container's by its runtime), or the cloud's.
fn gpu_runtime(image: &SandboxImage, placement: Location, runtime: &Runtime) -> &'static str {
    match placement {
        // Your cloud's machine types carry no GPU option (yet): no row.
        Location::Yours => "yours",
        // Nor do your other machines (their runtimes are not this Mac's),
        // nor Auto (the machine is not known yet).
        Location::Host => "host",
        Location::Auto => "auto",
        Location::Local => match image.local {
            Some(LocalEngine::Lume) => "lume",
            Some(LocalEngine::Qemu) => "qemu",
            Some(LocalEngine::Container) if *runtime == Runtime::Gvisor => "gvisor",
            // An external runtime provider offers no GPU option: no row.
            Some(LocalEngine::External(_)) => "external",
            _ => "container",
        },
    }
}

/// The GPU row for the effective runtime, and the option a create passes
/// (checked and offered).
pub fn gpu_row(
    state: &WizardState,
    env: &WizardEnv,
    image: &SandboxImage,
    runtime: &Runtime,
) -> (Option<GpuRow>, Option<String>) {
    let want = gpu_runtime(image, state.placement, runtime);
    let Some(choice) = env
        .gpus
        .as_ref()
        .and_then(|all| all.iter().find(|g| g.runtime == want))
    else {
        return (None, None);
    };
    let supported = choice.supported && image.gpu;
    let on = state.gpu && supported;
    let row = GpuRow {
        label: if choice.experimental {
            format!("{} (Experimental)", choice.label)
        } else {
            choice.label.clone()
        },
        on,
        enabled: supported,
        reason: (!choice.supported)
            .then(|| choice.reason.clone().filter(|r| !r.is_empty()))
            .flatten()
            .or_else(|| (!image.gpu).then(|| format!("Not available for {}", image.name))),
        learn_more_label: "Learn more".into(),
        learn_more_url: choice.learn_more.clone(),
    };
    (Some(row), on.then(|| choice.id.clone()))
}

/// The address form as drawn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddressView {
    /// The address has the right shape.
    pub valid: bool,
    /// Mark the field invalid.
    pub show_invalid: bool,
    /// "Add Space" is enabled.
    pub can_submit: bool,
    /// "Add Space" / "Connecting...".
    pub submit_label: String,
    /// Error line.
    pub error: Option<String>,
    /// What "Add Space" sends (trimmed), when it can be pressed.
    pub submit: Option<AddressSubmit>,
}

/// The `add` call "Add Space" makes.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddressSubmit {
    /// `host:port`, trimmed.
    pub url: String,
    /// Token, when given.
    pub token: Option<String>,
    /// Name, when given.
    pub name: Option<String>,
}

impl std::fmt::Debug for AddressSubmit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AddressSubmit")
            .field("url", &self.url)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("name", &self.name)
            .finish()
    }
}

/// One preset in the image suggestions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageSuggestion {
    /// Image ref (what picking it fills in).
    #[serde(rename = "ref")]
    pub image_ref: String,
    /// The image's name, shown after the ref.
    pub label: String,
    /// The keyboard highlight.
    pub highlighted: bool,
    /// The field holds this preset.
    pub selected: bool,
}

/// A catalog group of suggestions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuggestionGroup {
    /// Group id.
    pub id: String,
    /// Title.
    pub label: String,
    /// Matching presets.
    pub rows: Vec<ImageSuggestion>,
}

/// The image field: an editable reference with preset suggestions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageFieldView {
    /// The text.
    pub text: String,
    /// Show the suggestions (open and something matches).
    pub open: bool,
    /// The suggestions, filtered while typing.
    pub groups: Vec<SuggestionGroup>,
    /// One line when the ref cannot be used.
    pub error: Option<String>,
    /// The text is not a preset.
    pub custom: bool,
}

/// One field of the current step, in display order: what each shell
/// renders with its own control for `id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WizardField {
    /// `os`, `image`, `placement`, `kind`, `runtime`, `connect-cloud`,
    /// `cpus`, `memory`, `disk`, `name`,
    /// `open-when-ready`, `address`, `token`, `address-name`.
    pub id: String,
    /// Label (or the link's title).
    pub label: String,
    /// Placeholder.
    pub placeholder: Option<String>,
    /// One line under the field.
    pub error: Option<String>,
    /// Inside "Advanced".
    pub advanced: bool,
}

/// The shells' fixed words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WizardLabels {
    /// "Cancel".
    pub cancel: String,
    /// "Back".
    pub back: String,
    /// "Advanced".
    pub advanced: String,
}

/// A slider's value being typed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceEditView {
    /// Which slider.
    pub field: ResourceField,
    /// The text as typed.
    pub text: String,
    /// Why it cannot be used, in one line (the slider's limits).
    #[serde(default)]
    pub error: Option<String>,
}

/// The wizard as drawn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WizardView {
    /// Create or address.
    pub mode: WizardMode,
    /// 0..=3.
    pub step: u32,
    /// Step list.
    pub steps: Vec<StepView>,
    /// Step heading.
    pub title: String,
    /// OS tiles.
    pub os_tiles: Vec<Tile>,
    /// The image field.
    pub image_field: ImageFieldView,
    /// The image.
    pub image: SandboxImage,
    /// The "Run on" menu: This Mac, your machines that provide Spaces,
    /// then your connected clouds (with the "Your cloud" experiment).
    pub placements: Vec<PlacementOption>,
    /// The chosen entry's id ([`PlacementOption::id`]).
    pub placement_id: String,
    /// The connected cloud "Your cloud" creates in (`aws`).
    pub cloud: Option<String>,
    /// The machine of yours it creates on ([`SpaceHost::id`]).
    pub host: Option<String>,
    /// Why the chosen placement cannot be used.
    pub placement_error: Option<String>,
    /// Beside `placement_error` when a cloud of yours cannot run the image:
    /// the line to give an agent that runs it there by hand (Copy).
    #[serde(default)]
    pub placement_prompt: Option<String>,
    /// One line under "Run on" when This Mac cannot run the Space and no
    /// machine of yours is listed: how another Mac joins.
    #[serde(default)]
    pub placement_hint: Option<String>,
    /// Switches This Mac to the built-in runtime the Space needs, when it
    /// is set to use its own and that is missing.
    #[serde(default)]
    pub runtime_switch: Option<RuntimeSwitch>,
    /// Advanced shown.
    pub advanced: bool,
    /// Kind tiles: Container, Virtual machine, MicroVM.
    pub kind_tiles: Vec<Tile>,
    /// Runtime menu.
    pub runtimes: Vec<MenuOption>,
    /// Effective runtime.
    pub runtime: Runtime,
    /// The runtime menu has a choice.
    pub runtime_enabled: bool,
    /// Cores.
    pub cpus: u32,
    /// Slider min.
    pub min_cpus: u32,
    /// Slider max.
    pub max_cpus: u32,
    /// Memory slider min, GB.
    pub min_memory_gb: u32,
    /// Memory slider max, GB.
    pub max_memory_gb: u32,
    /// "2 cores".
    pub cpus_text: String,
    /// Memory GB.
    pub memory_gb: u32,
    /// "4 GB".
    pub memory_text: String,
    /// The disk slider shows (a local VM whose disk can grow).
    pub disk_editable: bool,
    /// Disk GB (the slider's value).
    pub disk_gb: u32,
    /// Disk slider min, GB (the image's size).
    pub min_disk_gb: u32,
    /// Disk slider max, GB.
    pub max_disk_gb: u32,
    /// "150 GB".
    pub disk_text: String,
    /// One quiet line under the slider: a VM disk is sparse, so it uses
    /// the unpacked size at first, up to the chosen size; and a resize
    /// when the chosen size is not the image's.
    pub disk_note: Option<String>,
    /// "Reset" while the chosen size is not the image's.
    pub disk_reset_label: Option<String>,
    /// The slider's tooltip: why it cannot go below the image's disk.
    pub disk_help: Option<String>,
    /// What it costs, in one line: `About $0.18/hour` (cloud, at this
    /// account's rates); `None` on the user's own hardware (this Mac, or a
    /// machine added by address) and when the cloud rates are unknown.
    pub price: Option<String>,
    /// The Resources step's lines under the sliders: kind, architecture,
    /// disk (or download), available.
    pub resource_facts: Vec<WizardFact>,
    /// One line when the Space does not fit where it is written (blocks
    /// Continue).
    pub resources_error: Option<String>,
    /// The GPU row (Resources), where the runtime offers a GPU.
    #[serde(default)]
    pub gpu: Option<GpuRow>,
    /// A slider's value being typed: the field shows instead of its number
    /// (its error is also the field's [`WizardField::error`]).
    #[serde(default)]
    pub resource_edit: Option<ResourceEditView>,
    /// Name as typed.
    pub name: String,
    /// The name the Space gets: the one typed, else the generated one
    /// (the Name field's placeholder).
    #[serde(default)]
    pub space_name: String,
    /// The name breaks the DNS-label rule.
    pub name_invalid: bool,
    /// Why, in one line.
    pub name_error: Option<String>,
    /// Open when ready.
    pub open_when_ready: bool,
    /// "No desktop stream for this image yet."
    pub stream_note: Option<String>,
    /// The Summary list.
    pub summary: Vec<Fact>,
    /// Continue is enabled.
    pub can_continue: bool,
    /// Back shows.
    pub show_back: bool,
    /// "Continue" or "Create Space".
    pub primary_label: String,
    /// What Create sends.
    pub plan: CreatePlan,
    /// The address form.
    pub address: AddressView,
    /// The fields of this step (or the address form), in order.
    pub fields: Vec<WizardField>,
    /// Fixed words.
    pub labels: WizardLabels,
}

fn runtime_word(r: &Runtime, kind: SpaceKind, os: SpaceOs) -> String {
    // On a PC the microVM runtime is QEMU on the Windows Hypervisor Platform.
    let label = match (r, os) {
        (Runtime::Firecracker, SpaceOs::Windows) => "QEMU (Windows Hypervisor Platform)".into(),
        _ => r.label(),
    };
    format!(
        "{} {} on {}",
        label,
        match kind {
            SpaceKind::Vm => "virtual machine",
            SpaceKind::Microvm => "microVM",
            SpaceKind::Container => "container",
        },
        os.this_machine_lower()
    )
}

/// The Space name rule, in one line.
pub const NAME_RULE: &str = "Lowercase letters, digits and dashes";

fn image_field(state: &WizardState, error: Option<String>, custom: bool) -> ImageFieldView {
    let rows = suggestion_rows(state);
    let highlight = state.suggest_index.map(|i| i as usize);
    let mut groups: Vec<SuggestionGroup> = Vec::new();
    for (index, (label, image)) in rows.iter().enumerate() {
        let row = ImageSuggestion {
            image_ref: image.image_ref.clone(),
            label: image.name.clone(),
            highlighted: highlight == Some(index),
            selected: !custom && image.image_ref == state.image_ref,
        };
        match groups.last_mut() {
            Some(g) if g.id == image.group => g.rows.push(row),
            _ => groups.push(SuggestionGroup {
                id: image.group.clone(),
                label: label.clone(),
                rows: vec![row],
            }),
        }
    }
    ImageFieldView {
        text: state.image_text.clone(),
        open: state.suggest_open && !groups.is_empty(),
        groups,
        error,
        custom,
    }
}

fn field(id: &str, label: &str) -> WizardField {
    WizardField {
        id: id.into(),
        label: label.into(),
        placeholder: None,
        error: None,
        advanced: false,
    }
}

/// The current step's fields, in order.
fn fields(
    state: &WizardState,
    image_error: Option<String>,
    placement_error: Option<String>,
    name_error: Option<String>,
    disk_editable: bool,
    resource_edit: Option<&ResourceEditView>,
) -> Vec<WizardField> {
    // A typed value's error is its field's.
    let typed = |id: &str| WizardField {
        error: resource_edit
            .filter(|e| e.field.id() == id)
            .and_then(|e| e.error.clone()),
        ..field(id, "")
    };
    let yours = state.placement == Location::Yours;
    match (state.mode, state.step) {
        (WizardMode::Address, _) => vec![
            WizardField {
                placeholder: Some("10.0.0.5:3211".into()),
                ..field("address", "Address")
            },
            WizardField {
                placeholder: Some("CUA_ENV_TOKEN".into()),
                ..field("token", "Token")
            },
            WizardField {
                placeholder: Some("Optional".into()),
                ..field("address-name", "Name")
            },
        ],
        (WizardMode::Create, 0) => vec![
            field("os", "System"),
            WizardField {
                placeholder: Some(IMAGE_PLACEHOLDER.into()),
                error: image_error,
                ..field("image", "Image")
            },
            WizardField {
                error: placement_error,
                ..field("placement", "Run on")
            },
            WizardField {
                advanced: true,
                ..field("kind", "Kind")
            },
            WizardField {
                advanced: true,
                ..field("runtime", "Runtime")
            },
        ]
        .into_iter()
        .chain(std::iter::once(field("connect-cloud", CONNECT_CLOUD_LABEL)))
        .collect(),
        // The cloud picks the machine: no sliders, its facts only.
        (WizardMode::Create, 1) if yours => vec![],
        (WizardMode::Create, 1) => {
            let mut f = vec![
                WizardField {
                    label: "CPU cores".into(),
                    ..typed("cpus")
                },
                WizardField {
                    label: "Memory".into(),
                    ..typed("memory")
                },
            ];
            if disk_editable {
                f.push(WizardField {
                    label: "Disk".into(),
                    ..typed("disk")
                });
            }
            f
        }
        (WizardMode::Create, 2) => vec![
            WizardField {
                // The name it gets when left empty.
                placeholder: Some(if state.generated_name.is_empty() {
                    "Optional".into()
                } else {
                    state.generated_name.clone()
                }),
                error: name_error,
                ..field("name", "Name")
            },
            field("open-when-ready", "Open when ready"),
        ],
        _ => vec![],
    }
}

/// One GiB: disks and memory are sized in binary units, labeled GB.
const GIB: u64 = 1 << 30;
/// The disk slider's ceiling, GB.
pub const MAX_DISK_GB: u32 = 1024;
/// The symbol a warning fact shows (SF Symbols; the web app maps it).
pub use crate::model::WARNING_SYMBOL;

/// `560 MB`, `1.2 GB`, `150 GB` (binary units, like the memory slider).
pub fn size_text(bytes: u64) -> String {
    let gb = bytes as f64 / GIB as f64;
    let mb = (bytes as f64 / (1u64 << 20) as f64).round();
    if mb < 1000.0 {
        format!("{} MB", mb.max(1.0) as u64)
    } else if gb < 10.0 {
        format!("{:.1} GB", (gb * 10.0).round() / 10.0)
    } else {
        format!("{} GB", gb.round() as u64)
    }
}

/// `3.3–7.3 GB`, `900 MB–2.1 GB`: a range, its unit said once when both ends
/// share it.
pub fn size_range_text(low: u64, high: u64) -> String {
    let (a, b) = (size_text(low), size_text(high));
    match (a.rsplit_once(' '), b.rsplit_once(' ')) {
        (Some((n, ua)), Some((_, ub))) if ua == ub => format!("{n}\u{2013}{b}"),
        _ => format!("{a}\u{2013}{b}"),
    }
}

/// `ARM`, `x64` (an OCI or Rust architecture name; others as they are).
pub fn arch_label(arch: &str) -> String {
    crate::model::arch_label(arch).unwrap_or(arch).to_string()
}

/// [`arch_label`] on a host of `os`: `arm64`, `x64` on Windows and Linux.
fn arch_label_on(os: SpaceOs, arch: &str) -> String {
    crate::model::arch_label_on(os, arch)
        .unwrap_or(arch)
        .to_string()
}

/// The platform that runs ([`crate::model::run_arch`]).
fn run_arch(image: &SandboxImage, placement: Location, host: Option<&str>) -> Option<String> {
    crate::model::run_arch(&image.arch, placement == Location::Local, host)
}

/// A container Space's disk range on this machine, bytes: what it takes at
/// first (the unpacked image plus the one-time Linux runtime download) up to
/// what it can take as it fills. The one place this is worked out: the
/// wizard's Disk row and the empty home's Linux card both read it.
pub fn container_footprint(s: &PlatformSize, runtime_download: u64) -> (u64, u64) {
    let low = s.unpacked.saturating_add(runtime_download);
    let high = low.saturating_add(s.disk).saturating_add(s.download);
    (low, high)
}

/// The one-time Linux runtime download the first Linux Space needs, bytes
/// (the managed runtime image; the wizard reads the live figure from the
/// storage probe, this is the figure a fresh Mac gets).
pub const LINUX_RUNTIME_DOWNLOAD_BYTES: u64 = 477_884_184;

/// What the first Linux Space on a fresh Mac takes, measured on a Mac mini
/// on 25 Oct 2026 (CUA-2281): about 180 s for the 456 MB runtime plus the
/// 1.1 GB image (download, unpack, runtime start), so bytes per second over
/// the whole first create.
pub const FIRST_RUN_BYTES_PER_SEC: f64 = 9_100_000.0;

/// Seconds a Linux Space takes to start once its image is on the Mac
/// (container create, start, cua-spacesd: 1 + 0.3 + 0.2 + 3.5 + 0.1 s
/// measured through the SDK, rounded up).
pub const CACHED_START_SECS: f64 = 6.0;

/// Seconds the first Linux Space takes: the downloads at the measured first
/// run's pace.
pub fn first_run_seconds(download: u64, runtime_download: u64) -> f64 {
    (download.saturating_add(runtime_download)) as f64 / FIRST_RUN_BYTES_PER_SEC + CACHED_START_SECS
}

/// "About 3 minutes", "About 1 minute", "A few seconds": a duration the way
/// a person would say it, rounded to the minute.
pub fn duration_text(secs: f64) -> String {
    if !secs.is_finite() || secs < 0.0 {
        return String::new();
    }
    if secs < 20.0 {
        return "A few seconds".into();
    }
    if secs < 50.0 {
        return "Under a minute".into();
    }
    let mins = (secs / 60.0).round().max(1.0) as u64;
    match mins {
        1 => "About 1 minute".into(),
        m if m < 60 => format!("About {m} minutes"),
        m => format!("About {} h {} min", m / 60, m % 60),
    }
}

/// The image's sizes on `arch` (else its first platform).
pub(crate) fn platform_size<'a>(
    image: &'a SandboxImage,
    arch: Option<&str>,
) -> Option<&'a PlatformSize> {
    let s = image.sizes.as_ref()?;
    arch.and_then(|a| s.platforms.iter().find(|p| p.arch == a))
        .or_else(|| s.platforms.first())
}

/// Whether the guest sees a larger disk: Lume grows a macOS clone's APFS
/// container before its first boot, and the Linux VM images grow their
/// root partition at boot (cloud-init growpart). Windows guests keep their
/// partition size, and a container's disk is its engine's.
pub fn disk_can_grow(image: &SandboxImage) -> bool {
    image.sizes.is_some()
        && match image.local {
            Some(LocalEngine::Lume) => true,
            Some(LocalEngine::Qemu) => image.os == SpaceOs::Linux,
            _ => false,
        }
}

/// The volume a local Space of `image` is written to.
fn volume_of<'a>(image: &SandboxImage, env: &'a WizardEnv) -> Option<&'a StorageVolume> {
    let s = env.storage.as_ref()?;
    match image.local.as_ref()? {
        LocalEngine::Lume => s.lume.as_ref(),
        LocalEngine::Qemu => s.qemu.as_ref(),
        LocalEngine::Container => s.container.as_ref(),
        LocalEngine::External(_) => None,
    }
}

/// The disk slider's range, GB: the image's size up to the smaller of
/// [`MAX_DISK_GB`] and the volume. `None` when the disk cannot grow.
fn disk_bounds(image: &SandboxImage, env: &WizardEnv) -> Option<(u32, u32)> {
    if !disk_can_grow(image) {
        return None;
    }
    let arch = run_arch(image, Location::Local, env.host_arch.as_deref());
    let min = platform_size(image, arch.as_deref())?.disk.div_ceil(GIB) as u32;
    let volume = volume_of(image, env).map_or(u32::MAX, |v| (v.total_bytes / GIB) as u32);
    Some((min, MAX_DISK_GB.min(volume).max(min)))
}

/// One line of the Resources step: a label and its value, with an optional
/// warning symbol and its tooltip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WizardFact {
    /// `kind`, `arch`, `disk`, `download`, `available`.
    pub id: String,
    /// Label.
    pub label: String,
    /// Value.
    pub value: String,
    /// A symbol after the value (`exclamationmark.triangle`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// The symbol's tooltip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
}

fn fact_line(id: &str, label: &str, value: String) -> WizardFact {
    WizardFact {
        id: id.into(),
        label: label.into(),
        value,
        symbol: None,
        help: None,
    }
}

/// What the Resources step says about disk and room, and whether the
/// Space fits.
struct DiskView {
    /// The slider's range, when the disk can grow here.
    bounds: Option<(u32, u32)>,
    /// The disk as it will be, GB.
    disk_gb: Option<u32>,
    /// The Resources facts (kind, architecture, disk, download, available).
    facts: Vec<WizardFact>,
    /// One line when the Space would not fit.
    error: Option<String>,
    /// The emulation tooltip, when the platform is not the host's.
    emulated: Option<String>,
    /// The platform that runs.
    arch: Option<String>,
    /// The line under the slider (the slider shows).
    note: Option<String>,
    /// The chosen size is not the image's.
    resized: bool,
    /// A container Space's Disk as one short line ("About 4\u{2013}8 GB"),
    /// from the same range as the full row.
    disk_short: Option<String>,
}

fn disk_view(state: &WizardState, image: &SandboxImage, env: &WizardEnv, os: SpaceOs) -> DiskView {
    let local = state.placement == Location::Local;
    let host = env.host_arch.as_deref();
    // A machine of yours runs its own platform: not guessed here (nor
    // where Auto places it).
    let arch = if matches!(state.placement, Location::Host | Location::Auto) {
        None
    } else {
        run_arch(image, state.placement, host)
    };
    let mut facts = vec![fact_line("kind", "Kind", image.variant.label().into())];
    let emulated = crate::model::emulation_warning_on(os, local, host, arch.as_deref());
    if let Some(a) = &arch {
        facts.push(WizardFact {
            symbol: emulated.as_ref().map(|_| WARNING_SYMBOL.to_string()),
            help: emulated.clone(),
            ..fact_line("arch", "Architecture", arch_label_on(os, a))
        });
    }
    let size = platform_size(image, arch.as_deref());
    let bounds = if local { disk_bounds(image, env) } else { None };
    let disk_gb = bounds
        .map(|(min, max)| state.disk_gb.unwrap_or(min).clamp(min, max))
        .or_else(|| size.map(|s| s.disk.div_ceil(GIB) as u32));
    // What is pulled is known with the storage probe; without it nothing
    // is said about a download.
    let pulled = env
        .storage
        .as_ref()
        .map(|s| s.pulled.contains(&image.image_ref));
    let download = size
        .filter(|_| local && pulled == Some(false))
        .map(|s| s.download);
    let runtime_download = env.storage.as_ref().map_or(0, |s| {
        if local && image.local == Some(LocalEngine::Container) {
            s.linux_runtime_download_bytes
        } else {
            0
        }
    });
    let runtime_suffix = (runtime_download > 0).then(|| {
        format!(
            "includes {} one-time Linux runtime download, shared by Linux Spaces",
            size_text(runtime_download)
        )
    });
    let mut disk_short = None;
    if let Some(s) = size {
        if bounds.is_none() {
            let footprint = if image.local == Some(LocalEngine::Container) {
                let (low, high) = container_footprint(s, runtime_download);
                let (a, b) = (low.div_ceil(GIB), high.div_ceil(GIB));
                disk_short = Some(if a == b {
                    format!("About {a} GB")
                } else {
                    format!("About {a}\u{2013}{b} GB")
                });
                format!("{} initially; grows with use", size_range_text(low, high))
            } else {
                size_text(s.disk)
            };
            let value = match download {
                Some(d) => format!("{footprint} (download {})", size_text(d)),
                None => footprint,
            };
            let value = match &runtime_suffix {
                Some(suffix) => format!("{value}; {suffix}"),
                None => value,
            };
            facts.push(fact_line("disk", "Disk", value));
        } else if let Some(d) = download {
            facts.push(fact_line("download", "Download", size_text(d)));
        }
    } else if let Some(suffix) = runtime_suffix {
        facts.push(fact_line("disk", "Disk", suffix));
    }
    let mut error = None;
    if local && let Some(v) = volume_of(image, env) {
        facts.push(fact_line(
            "available",
            "Available",
            format!("{} on {}", size_text(v.available_bytes), v.name),
        ));
        let reserve = env.storage.as_ref().map_or(0, |s| s.reserve_bytes);
        let need = size
            .filter(|_| pulled == Some(false))
            .map_or(0, |s| s.download.saturating_add(s.unpacked))
            .saturating_add(runtime_download);
        if need > 0 && v.available_bytes < need.saturating_add(reserve) {
            error = Some(format!(
                "Not enough space on {}: needs {}, {} available.",
                v.name,
                size_text(need.saturating_add(reserve)),
                size_text(v.available_bytes)
            ));
        }
    }
    let resized = bounds.is_some_and(|(min, _)| disk_gb.is_some_and(|d| d != min));
    let note = bounds.zip(disk_gb).zip(size).map(|((_, d), s)| {
        let uses = format!(
            "Uses about {} on {} at first, up to {d} GB as the Space fills it.",
            size_text(s.unpacked),
            os.this_machine_lower()
        );
        if resized {
            format!("The disk will be resized to {d} GB after downloading. {uses}")
        } else {
            uses
        }
    });
    DiskView {
        bounds,
        disk_gb,
        facts,
        error,
        emulated,
        arch,
        note,
        resized,
        disk_short,
    }
}

/// `state` with the placement it can have now: a cloud no longer offered
/// (the "Your cloud" experiment turned off) or a machine no longer listed
/// is this Mac again.
fn effective(state: &WizardState, env: &WizardEnv) -> WizardState {
    let placement = match state.placement {
        Location::Yours if offered_clouds(env).is_empty() => Location::Local,
        Location::Host if selected_host(state, env).is_none() => Location::Local,
        Location::Auto if env.hosts.is_empty() => Location::Local,
        p => p,
    };
    WizardState {
        placement,
        ..state.clone()
    }
}

/// This Mac's line: its engine for `image`, or why it cannot.
fn local_detail(image: &SandboxImage, env: &WizardEnv, os: SpaceOs) -> String {
    if !env.local_available {
        env.local_reason
            .clone()
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| "No local runtime found (Docker or Lume).".into())
    } else {
        image
            .local
            .as_ref()
            .map(|l| l.label_on(os))
            .unwrap_or_else(|| "Not available for this image.".into())
    }
}

/// A connected cloud's line for `image`: its machine and price, or why not.
fn your_cloud_detail(image: &SandboxImage, c: &ConnectedCloud) -> String {
    match cloud_offer(image, c).filter(|o| o.supported) {
        Some(o) => match cloud_price_text(o.usd_per_hour) {
            Some(p) => format!("{}, {}", o.machine_type, p.to_lowercase()),
            None => o.machine_type.clone(),
        },
        None => cloud_refusal(image, c).unwrap_or_default(),
    }
}

/// How a machine of yours is reached, in words.
fn via_text(host: &SpaceHost) -> &'static str {
    if host.via == "direct" {
        "Over Tailscale or your network"
    } else {
        "Through the Cua relay"
    }
}

/// What the "Run on" menu's Auto says.
pub const AUTO_PLACEMENT_DETAIL: &str =
    "Least-loaded of your machines: this Mac or one of your machines that provides Spaces.";

/// The "Run on" menu: Auto (while you have a machine that provides
/// Spaces), This Mac, each machine of yours that provides Spaces (disabled
/// with why while offline, not sharing or at its limit), then each
/// connected cloud while the "Your cloud" experiment is on.
pub fn placement_options(state: &WizardState, env: &WizardEnv) -> Vec<PlacementOption> {
    placement_options_on(state, env, SpaceOs::Macos)
}

/// [`placement_options`] in a shell on `os` ("This PC" on Windows, "This
/// computer" on Linux).
pub fn placement_options_on(
    state: &WizardState,
    env: &WizardEnv,
    os: SpaceOs,
) -> Vec<PlacementOption> {
    let state = &effective(state, env);
    let image = image_of(state);
    let placement = state.placement;
    let mut out = Vec::new();
    if !env.hosts.is_empty() {
        let enabled = can_place(&image, Location::Auto);
        out.push(PlacementOption {
            id: Location::Auto.as_str().into(),
            label: Location::Auto.label().into(),
            group: "auto".into(),
            selected: placement == Location::Auto,
            enabled,
            detail: if enabled {
                AUTO_PLACEMENT_DETAIL.into()
            } else {
                "This image runs only on this Mac.".into()
            },
        });
    }
    out.push(PlacementOption {
        id: "local".into(),
        label: Location::Local.label_on(os).into(),
        group: "this-mac".into(),
        selected: placement == Location::Local,
        enabled: image.local.is_some(),
        detail: local_detail(&image, env, os),
    });
    for h in &env.hosts {
        let why = host_refusal(&image, h);
        out.push(PlacementOption {
            id: format!("host:{}", h.id),
            label: match &why {
                Some((word, _)) => format!("{} ({word})", h.name),
                None => h.name.clone(),
            },
            group: "hosts".into(),
            selected: placement == Location::Host && state.host.as_deref() == Some(h.id.as_str()),
            enabled: why.is_none(),
            detail: why
                .map(|(_, line)| line)
                .unwrap_or_else(|| via_text(h).into()),
        });
    }
    let chosen = selected_cloud(state, env).map(|c| c.name.as_str());
    for c in offered_clouds(env) {
        out.push(PlacementOption {
            id: c.name.clone(),
            label: c.label.clone(),
            group: "clouds".into(),
            selected: placement == Location::Yours && chosen == Some(c.name.as_str()),
            enabled: true,
            detail: your_cloud_detail(&image, c),
        });
    }
    out
}

/// Why an x64 Windows image does not run on a Mac with Apple silicon.
const WINDOWS_ARM_ONLY_ON_MAC: &str = "This Mac runs ARM64 Windows at full speed. This image is x64 Windows, which it could only emulate, taking hours. Choose Windows 11.";

/// Why Windows is not offered on a Mac whose processor Cua cannot read: the
/// build to install depends on it (ARM64 on Apple silicon, x64 on Intel).
const WINDOWS_MAC_ARCH_UNKNOWN: &str = "Cua could not tell which processor this Mac has, so it cannot pick the Windows build to install.";

/// The wizard as drawn.
pub fn view(state: &WizardState, env: &WizardEnv) -> WizardView {
    view_on(state, env, SpaceOs::Macos)
}

/// [`view`] in a shell on `os`: the words for this machine ("This PC",
/// "This computer") and its architecture ("arm64", "x64") are that
/// system's. macOS gives the same view as [`view`].
pub fn view_on(state: &WizardState, env: &WizardEnv, os: SpaceOs) -> WizardView {
    let eff = effective(state, env);
    let state = &eff;
    let image = image_of(state);
    let placement = state.placement;
    let micro = microvm_support(state, env, os);
    let microvm = microvm_on(state, env, os);
    // What the Space is: a microVM boots the container image.
    let kind = if microvm {
        SpaceKind::Microvm
    } else {
        image.variant
    };
    let engines = match &micro {
        Ok(ready) if microvm => std::iter::once(Runtime::Auto)
            .chain(ready.iter().cloned())
            .collect(),
        _ => runtime_options(&image, placement),
    };
    let runtime = if engines.contains(&state.runtime_choice) {
        state.runtime_choice.clone()
    } else {
        engines.first().cloned().unwrap_or(Runtime::Auto)
    };
    let kinds = kind_options(&base_of(state), placement);
    let cloud = selected_cloud(state, env);
    let yours = placement == Location::Yours;
    let host = selected_host(state, env).filter(|_| placement == Location::Host);
    let host_why = host.and_then(|h| host_refusal(&image, h)).map(|(_, l)| l);
    let offer = cloud
        .and_then(|c| cloud_offer(&image, c))
        .filter(|o| o.supported);
    let refusal = |i: &SandboxImage| match cloud {
        Some(c) => cloud_refusal(i, c),
        None => Some(YOUR_CLOUD_CONNECT_DETAIL.to_string()),
    };
    let placeable = can_place(&image, placement);
    // A microVM is chosen only where it can run.
    let local_ready = (microvm && placement == Location::Local) || local_ready(&image, env);
    let runtime_switch = (placement == Location::Local && !microvm)
        .then(|| runtime_switch(&image, env))
        .flatten();
    // Your other machines cannot run an external runtime provider's image.
    let placement_hint = (placement == Location::Local
        && !local_ready
        && !microvm
        && image.local.is_some()
        && !matches!(image.local, Some(LocalEngine::External(_)))
        && usable_host(&image, env).is_none())
    .then(|| match env.hosts.iter().find(|h| !h.online) {
        // Yours, but its service is down: how it comes back.
        Some(h) => format!(
            "{name} is offline. Open Cua Spaces on {name}; once it is back, choose it in Run on.",
            name = h.name
        ),
        // Yours and online, but its owner stopped sharing it.
        None => match env.hosts.iter().find_map(SpaceHost::stopped_sharing) {
            Some(line) => line,
            None if env.hosts.is_empty() => other_machine_hint(os).to_string(),
            None => String::new(),
        },
    })
    .filter(|h| !h.is_empty());
    let placement_ready = match placement {
        Location::Local => local_ready,
        Location::Yours => offer.is_some(),
        Location::Host => host.is_some() && host_why.is_none(),
        // This Mac or a machine of yours that can take it now.
        Location::Auto => microvm || local_ready || usable_host(&image, env).is_some(),
    };
    let name = state.name.trim().to_string();
    let name_invalid = !name.is_empty() && !valid_space_name(&name);
    // Left empty, the Space gets the name generated when the wizard opened.
    let space_name = if name.is_empty() {
        state.generated_name.clone()
    } else {
        name.clone()
    };
    let resource_edit = state.resource_edit.as_ref().map(|e| ResourceEditView {
        field: e.field,
        text: e.text.clone(),
        error: typed_value(state, env, e).err().filter(|m| !m.is_empty()),
    });
    let custom = custom_ref(state).is_some();
    let image_error = validate_image_ref(&state.image_text);
    let mut disk = disk_view(state, &image, env, os);
    if microvm {
        for f in disk.facts.iter_mut().filter(|f| f.id == "kind") {
            f.value = kind.label().into();
        }
    }
    // A Windows image this Mac has no build for (x64 Server on Apple silicon).
    let windows_blocked = os == SpaceOs::Macos
        && image.os == SpaceOs::Windows
        && !windows_runs_on_this_mac(&image, env);
    let can_continue = image.os != SpaceOs::Unknown
        && !windows_blocked
        && match state.step {
            0 => placeable && placement_ready && image_error.is_none(),
            1 => disk.error.is_none() && resource_edit.as_ref().is_none_or(|e| e.error.is_none()),
            2 => !name_invalid,
            _ => true,
        };
    let images = &catalog().images;
    let pressed_os = selected_os(state);
    let host_os = os;
    let os_tiles = [
        (SpaceOs::Linux, "Linux", "Ubuntu desktop with cua-spacesd"),
        (SpaceOs::Macos, "macOS", "Apple silicon VM through Lume"),
        (SpaceOs::Windows, "Windows", "Windows Server VM"),
    ]
    .into_iter()
    .map(|(os, title, detail)| {
        // In your cloud, a system it cannot run is greyed out with why.
        let why = yours
            .then(|| {
                let mut of_os = images.iter().filter(|i| i.os == os).peekable();
                of_os.peek()?;
                let reasons: Vec<String> = of_os.map(&refusal).collect::<Option<_>>()?;
                reasons.into_iter().next()
            })
            .flatten();
        // Windows Spaces on a Mac: offered where an image built here has a build
        // for this Mac (Windows 11 on Apple silicon). Greyed out, with why, on
        // a Mac whose processor is unknown.
        let no_build = host_os == SpaceOs::Macos
            && os == SpaceOs::Windows
            && !images.iter().any(|i| windows_runs_on_this_mac(i, env));
        Tile {
            id: os.as_str().into(),
            title: title.into(),
            detail: if no_build {
                WINDOWS_MAC_ARCH_UNKNOWN.to_string()
            } else {
                why.clone().unwrap_or_else(|| detail.into())
            },
            pressed: pressed_os == Some(os),
            enabled: !no_build && images.iter().any(|i| i.os == os) && why.is_none(),
        }
    })
    .collect();
    let placements = placement_options_on(state, env, os);
    let placement_id = placements
        .iter()
        .find(|o| o.selected)
        .map(|o| o.id.clone())
        .unwrap_or_else(|| "local".into());
    let placement_prompt = (!placement_ready && placeable && placement == Location::Yours)
        .then_some(cloud)
        .flatten()
        .filter(|c| cloud_refusal(&image, c).is_some())
        .map(|c| crate::agent_prompts::add_machine_prompt(&image, &c.title));
    let placement_error = (!placement_ready && placeable).then(|| match placement {
        Location::Yours => match cloud {
            Some(c) => cloud_refusal(&image, c)
                .unwrap_or_else(|| format!("{} does not run this image.", c.title)),
            None => YOUR_CLOUD_CONNECT_DETAIL.to_string(),
        },
        Location::Host => host_why
            .clone()
            .unwrap_or_else(|| "Choose a machine.".to_string()),
        Location::Auto => "None of your machines can take it now.".to_string(),
        Location::Local if runtime_switch.is_some() => match image.local {
            Some(LocalEngine::Container) => {
                format!(
                    "No container engine is running on {}.",
                    os.this_machine_lower()
                )
            }
            _ => format!(
                "{}\u{2019}s own Lume isn\u{2019}t installed.",
                os.this_machine()
            ),
        },
        Location::Local if lume_needs_apple_silicon(&image, env) => {
            MACOS_NEEDS_APPLE_SILICON.to_string()
        }
        Location::Local => {
            if let Some(LocalEngine::External(n)) = &image.local {
                let label = external_runtime_label(n);
                match local_engine_detail(&image, env) {
                    Some(why) => format!("{label} is not ready on this Mac: {why}."),
                    None => format!("{label} is not ready on this Mac."),
                }
            } else if env.local_available {
                let what = match image.local {
                    Some(LocalEngine::Lume) => "Lume",
                    Some(LocalEngine::Qemu) => "QEMU",
                    _ => "container",
                };
                let why = local_engine_detail(&image, env);
                if image.local == Some(LocalEngine::Qemu)
                    && os == SpaceOs::Windows
                    && why
                        .as_deref()
                        .is_none_or(|w| w.starts_with("QEMU not found"))
                {
                    // Cua never installs QEMU on Windows: say what to get.
                    WINDOWS_QEMU_MISSING.to_string()
                } else if image.local == Some(LocalEngine::Qemu)
                    && os == SpaceOs::Macos
                    && image.os == SpaceOs::Windows
                {
                    // Windows on a Mac runs in QEMU with Apple's hypervisor.
                    match why {
                        Some(why) => format!("Needs QEMU: {why}."),
                        None => "Needs QEMU, which is not installed on this Mac.".to_string(),
                    }
                } else {
                    match why {
                        Some(why) => {
                            format!("{} cannot run {what} Spaces: {why}.", os.this_machine())
                        }
                        None => format!("{} cannot run {what} Spaces.", os.this_machine()),
                    }
                }
            } else {
                env.local_reason
                    .clone()
                    .filter(|r| !r.is_empty())
                    .unwrap_or_else(|| "No local runtime found.".into())
            }
        }
    });
    // A Windows image this Mac could only emulate (Server, or Windows 10, on
    // Apple silicon): said in words, with the one that runs natively.
    let windows_hint = (windows_blocked
        && image.os == SpaceOs::Windows
        && images.iter().any(|i| windows_runs_on_this_mac(i, env)))
    .then(|| WINDOWS_ARM_ONLY_ON_MAC.to_string());
    let placement_error = windows_hint.or(placement_error);
    let mut kind_tiles: Vec<Tile> = [SpaceKind::Container, SpaceKind::Vm]
        .into_iter()
        .map(|k| {
            let option = kinds.iter().find(|o| o.kind == k);
            // In your cloud, a kind it cannot run is greyed out with why.
            let why = option.filter(|_| yours).and_then(|o| refusal(&o.image));
            Tile {
                id: k.as_str().into(),
                title: k.label().into(),
                detail: why.clone().unwrap_or_default(),
                pressed: kind == k,
                enabled: option.is_some() && why.is_none(),
            }
        })
        .collect();
    // MicroVM where the machine can boot one, else greyed out. Why not is
    // Settings' (Advanced, Runtimes: `local_microvm_status`), not New Space's.
    kind_tiles.push(Tile {
        id: SpaceKind::Microvm.as_str().into(),
        title: SpaceKind::Microvm.label().into(),
        detail: String::new(),
        pressed: microvm,
        enabled: micro.is_ok(),
    });
    // The runtime a microVM runs on: the one chosen, else the one the
    // machine picks.
    let microvm_runtime = match placement {
        _ if !microvm => None,
        Location::Local if runtime != Runtime::Auto => Some(runtime.clone()),
        Location::Local => engines.get(1).cloned(),
        Location::Host => host.and_then(host_microvm_runtime),
        _ => None,
    };
    let engine_text = match placement {
        Location::Local => match &image.local {
            _ if microvm => {
                runtime_word(microvm_runtime.as_ref().unwrap_or(&Runtime::Auto), kind, os)
            }
            // A provider is its own engine: "macOS VMs on this Mac".
            Some(l @ LocalEngine::External(_)) => l.label_on(os),
            Some(l) if runtime == Runtime::Auto => l.technical_label_on(os),
            Some(_) => runtime_word(&runtime, image.variant, os),
            None => format!("Not available on {}", os.this_machine_lower()),
        },
        Location::Yours => match offer {
            Some(o) if !o.machine_type.is_empty() => {
                format!("{} on {}", kind.label(), o.machine_type)
            }
            _ => kind.label().to_string(),
        },
        // The machine picks its own engine.
        Location::Host => match (host, &microvm_runtime) {
            (Some(h), Some(r)) => format!("{} {} on {}", r.label(), kind.label(), h.name),
            (Some(h), None) => format!("{} on {}", kind.label(), h.name),
            _ => kind.label().to_string(),
        },
        Location::Auto => kind.label().to_string(),
    };
    let cores = |n: u32| format!("{n} {}", if n == 1 { "core" } else { "cores" });
    let local = placement == Location::Local;
    let (cpus, memory_gb) = effective_size(state, env);
    let ((min_cpus, max_cpus), (min_memory_gb, max_memory_gb)) = size_ranges(placement, env);
    // No price on the user's own hardware (this Mac, one of your machines,
    // or a machine added by address): only a cloud of yours shows one.
    let price = if local
        || matches!(placement, Location::Host | Location::Auto)
        || state.mode == WizardMode::Address
    {
        None
    } else {
        offer.and_then(|o| cloud_price_text(o.usd_per_hour))
    };
    // When a Space in your cloud deletes itself.
    let lifetime = cloud.filter(|_| yours).map(|c| ttl_text(c.ttl_hours));
    let mut summary = vec![
        Fact {
            label: "System".into(),
            value: if custom {
                image.os.label().to_string()
            } else {
                image.name.clone()
            },
            copy: None,
            help: None,
            warning: None,
        },
        Fact {
            label: "Image".into(),
            value: image.image_ref.clone(),
            copy: None,
            help: None,
            warning: None,
        },
        Fact {
            label: "Runs on".into(),
            value: match (cloud.filter(|_| yours), host) {
                (Some(c), _) => c.label.clone(),
                (None, Some(h)) => h.name.clone(),
                _ => match &image.local {
                    // "Linux, on this Mac": the plain words, not the engine's.
                    Some(l @ LocalEngine::Container) if local => l.label_on(os),
                    _ => placement.label_on(os).into(),
                },
            },
            copy: None,
            help: None,
            warning: None,
        },
        Fact {
            label: "Kind".into(),
            value: kind.label().into(),
            copy: None,
            help: None,
            warning: None,
        },
    ];
    // The cloud's machine decides its architecture: not guessed here.
    if let Some(a) = disk.arch.as_ref().filter(|_| !yours) {
        summary.push(Fact {
            label: "Architecture".into(),
            value: match &disk.emulated {
                Some(_) => format!("{} (emulated)", arch_label_on(os, a)),
                None => arch_label_on(os, a),
            },
            copy: None,
            help: disk.emulated.clone(),
            warning: None,
        });
    }
    summary.extend([Fact {
        label: "Runtime".into(),
        value: engine_text,
        copy: None,
        help: None,
        warning: None,
    }]);
    if !yours {
        summary.push(Fact {
            label: "Resources".into(),
            value: match disk
                .disk_gb
                .filter(|_| local && image.variant == SpaceKind::Vm)
            {
                Some(d) => format!("{}, {memory_gb} GB memory, {d} GB disk", cores(cpus)),
                None => format!("{}, {memory_gb} GB memory", cores(cpus)),
            },
            copy: None,
            help: None,
            warning: None,
        });
    }
    summary.extend(
        disk.facts
            .iter()
            .find(|f| f.id == "disk")
            .filter(|_| local && image.local == Some(LocalEngine::Container))
            .map(|f| Fact {
                label: f.label.clone(),
                // One short line; the full breakdown is the tooltip.
                value: disk.disk_short.clone().unwrap_or_else(|| f.value.clone()),
                copy: None,
                help: disk
                    .disk_short
                    .as_ref()
                    .map(|_| f.value.clone())
                    .or_else(|| f.help.clone()),
                warning: None,
            }),
    );
    // One short line; nothing when the cloud rates are unknown.
    if let Some(value) = price.clone() {
        summary.push(Fact {
            label: "Cost".into(),
            value,
            copy: None,
            help: None,
            warning: None,
        });
    }
    if let Some(value) = lifetime.clone() {
        summary.push(Fact {
            label: "Deletes itself".into(),
            value,
            copy: None,
            help: None,
            warning: None,
        });
    }
    // No GPU option on a microVM.
    let (gpu, gpu_option) = if microvm {
        (None, None)
    } else {
        gpu_row(state, env, &image, &runtime)
    };
    if let Some(row) = gpu.as_ref().filter(|r| r.on) {
        summary.push(Fact {
            label: "GPU".into(),
            value: row.label.clone(),
            copy: None,
            help: None,
            warning: None,
        });
    }
    summary.push(Fact {
        label: "Name".into(),
        value: if space_name.is_empty() {
            "Chosen automatically".into()
        } else {
            space_name.clone()
        },
        copy: None,
        help: None,
        warning: None,
    });
    summary.push(Fact {
        label: "When ready".into(),
        value: if state.open_when_ready {
            "Open the desktop"
        } else {
            "Stay in the list"
        }
        .into(),
        copy: None,
        help: None,
        warning: None,
    });
    let plan = CreatePlan {
        placement,
        cloud: cloud.filter(|_| yours).map(|c| c.name.clone()),
        host: host.map(|h| h.id.clone()),
        image: image.clone(),
        kind: microvm.then_some(SpaceKind::Microvm),
        runtime: runtime.clone(),
        name: (!space_name.is_empty()).then(|| space_name.clone()),
        // In your cloud the machine type sets the size.
        cpus: (!yours).then_some(cpus),
        memory_mb: (!yours).then_some(memory_gb * 1024),
        // Only a disk larger than the image's is asked for.
        disk_gb: disk
            .bounds
            .zip(disk.disk_gb)
            .filter(|((min, _), d)| d > min)
            .map(|(_, d)| d),
        open_when_ready: state.open_when_ready,
        open_desktop: state.open_when_ready && image.spacesd,
        gpu: gpu_option,
    };
    let name_error = name_invalid.then(|| NAME_RULE.to_string());
    let placement_error_for_fields = placement_error.clone();
    let addr = &state.address;
    let valid = looks_like_address(&addr.url);
    WizardView {
        mode: state.mode,
        step: state.step,
        steps: STEPS
            .iter()
            .enumerate()
            .map(|(i, l)| StepView {
                label: (*l).into(),
                state: match (i as u32).cmp(&state.step) {
                    std::cmp::Ordering::Less => StepState::Done,
                    std::cmp::Ordering::Equal => StepState::Current,
                    std::cmp::Ordering::Greater => StepState::Todo,
                },
            })
            .collect(),
        title: match state.mode {
            WizardMode::Address => "Connect by address",
            WizardMode::Create => match state.step {
                0 => "Choose a system",
                1 => "Resources",
                2 => "Options",
                _ => "Summary",
            },
        }
        .into(),
        os_tiles,
        image_field: image_field(state, image_error.clone(), custom),
        image: image.clone(),
        placements,
        placement_id,
        cloud: cloud.map(|c| c.name.clone()),
        host: host.map(|h| h.id.clone()),
        placement_error,
        placement_prompt,
        placement_hint,
        runtime_switch,
        advanced: state.advanced,
        kind_tiles,
        runtimes: engines
            .iter()
            .map(|r| MenuOption {
                value: r.as_str().into(),
                label: r.label(),
            })
            .collect(),
        runtime,
        runtime_enabled: engines.len() >= 2,
        cpus,
        min_cpus,
        max_cpus,
        min_memory_gb,
        max_memory_gb,
        cpus_text: cores(cpus),
        memory_gb,
        memory_text: format!("{memory_gb} GB"),
        disk_editable: disk.bounds.is_some(),
        disk_gb: disk.disk_gb.unwrap_or(0),
        min_disk_gb: disk.bounds.map_or(0, |b| b.0),
        max_disk_gb: disk.bounds.map_or(0, |b| b.1),
        disk_text: disk.disk_gb.map(|d| format!("{d} GB")).unwrap_or_default(),
        disk_note: disk.note.clone(),
        disk_reset_label: disk.resized.then(|| "Reset".into()),
        disk_help: disk
            .bounds
            .map(|(min, _)| format!("A VM disk cannot shrink below the image's {min} GB.")),
        price,
        resource_facts: if yours {
            let mut f = vec![fact_line("kind", "Kind", image.variant.label().into())];
            if let Some(o) = offer.filter(|o| !o.machine_type.is_empty()) {
                f.push(fact_line("machine", "Computer", o.machine_type.clone()));
            }
            if let Some(l) = lifetime.clone() {
                f.push(fact_line("lifetime", "Deletes itself", l));
            }
            f
        } else {
            disk.facts.clone()
        },
        resources_error: disk.error.clone(),
        gpu,
        resource_edit: resource_edit.clone(),
        name: state.name.clone(),
        space_name: space_name.clone(),
        name_invalid,
        name_error: name_error.clone(),
        open_when_ready: state.open_when_ready,
        stream_note: (!image.spacesd).then(|| "No desktop stream for this image yet.".into()),
        summary,
        can_continue,
        show_back: state.step > 0,
        primary_label: if state.step < 3 {
            "Continue"
        } else {
            "Create Space"
        }
        .into(),
        plan,
        address: AddressView {
            valid,
            show_invalid: !addr.url.is_empty() && !valid,
            can_submit: valid && !addr.busy,
            submit_label: if addr.busy {
                "Connecting\u{2026}"
            } else {
                "Add Space"
            }
            .into(),
            error: addr.error.clone(),
            submit: (valid && !addr.busy).then(|| {
                let opt = |t: &str| Some(t.trim().to_string()).filter(|t| !t.is_empty());
                AddressSubmit {
                    url: addr.url.trim().to_string(),
                    token: opt(&addr.token),
                    name: opt(&addr.name),
                }
            }),
        },
        fields: fields(
            state,
            image_error,
            placement_error_for_fields,
            name_error,
            disk.bounds.is_some(),
            resource_edit.as_ref(),
        ),
        labels: WizardLabels {
            cancel: "Cancel".into(),
            back: "Back".into(),
            advanced: "Advanced".into(),
        },
    }
}

/* ---- First Space: one click from an empty list ------------------------- */

/// A one-click create on this machine with the wizard's defaults: the first
/// run's "Give your agent its own Space" card and the Spaces page offer it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FirstSpaceOffer {
    /// `linux`, `omarchy`, `macos`: what the person picks.
    pub id: String,
    /// The guest system (`linux`, `macos`): its icon.
    pub os: SpaceOs,
    /// The catalog's image reference.
    pub image: String,
    /// "Ubuntu 24.04", "Omarchy", "macOS Tahoe 26".
    pub name: String,
    /// "1.2 GB download", "Already downloaded"; none when not measured.
    pub size: Option<String>,
    /// "about 2 min", "10 to 30 min the first time".
    pub time: String,
    /// Why it can't be created here now (the wizard's words). Only Linux is
    /// ever offered blocked: the others are left out instead.
    pub blocked: Option<String>,
    /// The create's arguments: the wizard's plan with its defaults.
    pub args: CreateSpaceArgs,
}

/// What the offers say while this machine's runtimes or free space are not
/// read yet: a VM that may not fit or run here is not offered until they are.
pub const OFFER_NOT_CHECKED: &str = "Still checking this machine.";

/// Why a macOS VM can't run on a host of this architecture, or none.
pub const MACOS_NEEDS_APPLE_SILICON: &str = "macOS Spaces need a Mac with Apple silicon.";

/// `arm64` or `amd64` for an architecture name (`aarch64`, `x86_64`, `x64`).
pub(crate) fn arch_word(arch: Option<&str>) -> Option<&'static str> {
    match arch?.to_ascii_lowercase().as_str() {
        "arm64" | "aarch64" => Some("arm64"),
        "amd64" | "x86_64" | "x64" => Some("amd64"),
        _ => None,
    }
}

/// The catalog's Linux slim tier as a container (about 0.5 GB to pull), when
/// published: what the first Linux Space of Ask first is, because that is the Space
/// the daemon keeps ready (Warm start).
fn slim_linux_ref() -> Option<String> {
    catalog()
        .images
        .iter()
        .find(|i| {
            i.published
                && i.os == SpaceOs::Linux
                && i.tier == Some(ImageTier::Slim)
                && i.group == "canonical"
                && !i.image_ref.ends_with("-disk")
        })
        .map(|i| i.image_ref.clone())
}

/// The catalog's Omarchy (an amd64 VM), when published.
fn omarchy_ref() -> Option<String> {
    catalog()
        .images
        .iter()
        .find(|i| {
            i.published
                && i.distro.as_ref().is_some_and(|d| d.id == "omarchy")
                && !i.image_ref.ends_with("-disk")
        })
        .map(|i| i.image_ref.clone())
}

/// The catalog's full macOS (the slim one is about as big), when published.
fn macos_ref() -> Option<String> {
    let catalog = catalog();
    let mac: Vec<&SandboxImage> = catalog
        .images
        .iter()
        .filter(|i| i.published && i.os == SpaceOs::Macos && i.group == "canonical")
        .collect();
    mac.iter()
        .find(|i| i.tier != Some(ImageTier::Slim))
        .or_else(|| mac.first())
        .map(|i| i.image_ref.clone())
}

/// The Spaces a person can create here in one click, in order: Linux (a
/// small download, ready in a couple of minutes), then Omarchy on an x64
/// machine, then macOS on a Mac with Apple silicon. Each is the wizard's
/// own plan for that image on this machine, so the same rules apply.
///
/// Only Linux is offered when it can't be created (with the reason, so the
/// person can fix it). Omarchy and macOS are offered only where they can
/// run now: the right architecture, a ready runtime, and room on the disk
/// for the catalog's download plus the unpacked image (less what is already
/// pulled). Until this machine's runtimes and free space are read, they are
/// left out rather than offered on a guess.
pub fn first_space_offers(env: &WizardEnv, host_os: SpaceOs) -> Vec<FirstSpaceOffer> {
    let local = WizardEnv {
        default_location: Location::Local,
        ..env.clone()
    };
    let arch = arch_word(local.host_arch.as_deref());
    let mut linux = view_on(&initial(&local), &local, host_os).image.image_ref;
    // The Space Warm start keeps ready is the slim tier: the first Linux Space is made
    // from it too, so Create claims it.
    if let Some(slim) = slim_linux_ref() {
        linux = slim;
    }
    let mut wanted: Vec<(&str, String)> = vec![("linux", linux)];
    if arch == Some("amd64")
        && let Some(r) = omarchy_ref()
    {
        wanted.push(("omarchy", r));
    }
    if host_os == SpaceOs::Macos
        && arch == Some("arm64")
        && let Some(r) = macos_ref()
    {
        wanted.push(("macos", r));
    }
    let pulled: Vec<String> = local
        .storage
        .as_ref()
        .map(|s| s.pulled.clone())
        .unwrap_or_default();
    let mut offers = vec![];
    for (id, image_ref) in wanted {
        let Some((system, blocked)) = local_plan(&local, host_os, &image_ref) else {
            continue;
        };
        let checked = local.storage.is_some() && local.local_backends.is_some();
        let blocked = if id == "linux" || checked {
            blocked
        } else {
            Some(OFFER_NOT_CHECKED.to_string())
        };
        if id != "linux" && blocked.is_some() {
            continue;
        }
        let cached = local.storage.is_some() && pulled.contains(&image_ref);
        let size = if cached {
            Some("Already downloaded".to_string())
        } else {
            platform_size(&system.image, arch)
                .map(|p| format!("{} download", size_text(p.download)))
        };
        let time = match (id, cached) {
            ("linux", true) => "under a minute",
            ("linux", false) => "about 2 min",
            ("omarchy", true) => "under a minute",
            ("omarchy", false) => "about 3 min the first time",
            (_, true) => "a few minutes",
            (_, false) => "10 to 30 min the first time",
        };
        offers.push(FirstSpaceOffer {
            id: id.into(),
            os: system.image.os,
            image: image_ref,
            name: system.image.name.clone(),
            size,
            time: time.into(),
            blocked,
            args: create_args(&system.plan),
        });
    }
    offers
}

/// The wizard's own plan for `image_ref` on this machine with its defaults,
/// and why it can't be created here (a system this machine can't run, no
/// runtime, no room), or none. `None` when the catalog has no such image.
pub(crate) fn local_plan(
    env: &WizardEnv,
    host_os: SpaceOs,
    image_ref: &str,
) -> Option<(WizardView, Option<String>)> {
    let mut state = reduce(
        &initial(env),
        &WizardAction::ChooseImage {
            image_ref: image_ref.into(),
        },
        env,
    );
    state = reduce(
        &state,
        &WizardAction::ChoosePlacement { on: "local".into() },
        env,
    );
    let system = view_on(&state, env, host_os);
    if system.image.image_ref != image_ref {
        return None;
    }
    let resources = view_on(
        &WizardState {
            step: 1,
            ..state.clone()
        },
        env,
        host_os,
    );
    let blocked = if system.can_continue {
        resources.resources_error.clone()
    } else {
        Some(
            system
                .placement_error
                .clone()
                .unwrap_or_else(|| format!("{} can\u{2019}t run it.", host_os.this_machine())),
        )
    };
    Some((system, blocked))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `s` placed in the user's own cloud (no estimate of its own: the
    /// remote paths of the view).
    fn in_cloud(s: &WizardState) -> WizardState {
        WizardState {
            placement: Location::Yours,
            picked: true,
            ..s.clone()
        }
    }

    /// `e` with one connected cloud of the user's, so a placement in it holds.
    fn with_cloud(e: &WizardEnv) -> WizardEnv {
        WizardEnv {
            clouds: vec![aws()],
            ..e.clone()
        }
    }

    fn env() -> WizardEnv {
        WizardEnv {
            default_location: Location::Local,
            local_available: true,
            local_reason: None,
            local_backends: Some(vec!["docker".into()]),
            local_details: None,
            max_cpus: 8,
            host_arch: Some("arm64".into()),
            lume_source: None,
            linux_source: None,
            storage: None,
            clouds: vec![],
            hosts: vec![],
            experiments: Default::default(),
            gpus: None,
            name_seed: Some(0x2a),
        }
    }

    fn lume_gpu(supported: bool) -> GpuChoice {
        GpuChoice {
            runtime: "lume".into(),
            id: "paravirtual".into(),
            label: "GPU acceleration".into(),
            experimental: true,
            supported,
            reason: (!supported).then(|| "Needs a Mac with Apple silicon".into()),
            learn_more: Some("https://cua.ai/docs/lume/guides/gpu-passthrough".into()),
        }
    }

    #[test]
    fn macos_limit_counts_spaces_and_other_vms() {
        assert_eq!(macos_limit_text(1, None), None);
        assert_eq!(macos_limit_text(1, Some(1)), None);
        assert_eq!(
            macos_limit_text(2, Some(2)).as_deref(),
            Some(
                "This Mac is already running 2 macOS Spaces, the most Apple's macOS license allows at once. Stop one, then create this one."
            )
        );
        // macOS VMs that aren't Spaces (Lume's own, another app's) count too.
        assert_eq!(
            macos_limit_text(0, Some(2)).as_deref(),
            Some(
                "This Mac is already running 2 macOS virtual machines, the most Apple's macOS license allows at once. Stop one, then create this one."
            )
        );
        assert_eq!(
            crate::dispatch::call_value(
                "wizard.macosLimit",
                serde_json::json!({"spacesBusy": 0, "vmsRunning": 3})
            )
            .unwrap(),
            serde_json::json!(
                "This Mac is already running 3 macOS virtual machines, the most Apple's macOS license allows at once. Stop one, then create this one."
            )
        );
        assert_eq!(
            crate::dispatch::call_value("wizard.macosLimit", serde_json::json!({"spacesBusy": 1}))
                .unwrap(),
            serde_json::Value::Null
        );
    }

    #[test]
    fn the_gpu_row_shows_where_the_runtime_offers_a_gpu() {
        let mut e = env();
        e.local_backends = Some(vec!["docker".into(), "lume".into()]);
        e.gpus = Some(vec![lume_gpu(true)]);
        let s = reduce(
            &initial(&e),
            &WizardAction::ChooseOs { os: SpaceOs::Macos },
            &e,
        );
        let row = view(&s, &e).gpu.expect("a macOS VM on Lume has one");
        assert_eq!(row.label, "GPU acceleration (Experimental)");
        assert!(row.enabled && !row.on && row.reason.is_none());
        assert_eq!(row.learn_more_label, "Learn more");
        assert_eq!(
            row.learn_more_url.as_deref(),
            Some("https://cua.ai/docs/lume/guides/gpu-passthrough")
        );
        assert_eq!(view(&s, &e).plan.gpu, None, "off until checked");
        let s = reduce(&s, &WizardAction::SetGpu { on: true }, &e);
        let v = view(&s, &e);
        assert!(v.gpu.as_ref().unwrap().on);
        assert_eq!(create_args(&v.plan).gpu.as_deref(), Some("paravirtual"));
        assert!(
            v.summary
                .iter()
                .any(|f| f.label == "GPU" && f.value == "GPU acceleration (Experimental)")
        );
        // A Linux container here has no GPU: no row, and nothing passed.
        let linux = reduce(&s, &WizardAction::ChooseOs { os: SpaceOs::Linux }, &e);
        let v = view(&linux, &e);
        assert_eq!((v.gpu, v.plan.gpu), (None, None));
        // Where the host cannot: disabled with the reason, never passed.
        e.gpus = Some(vec![lume_gpu(false)]);
        let v = view(&s, &e);
        let row = v.gpu.unwrap();
        assert!(!row.enabled && !row.on);
        assert_eq!(
            row.reason.as_deref(),
            Some("Needs a Mac with Apple silicon")
        );
        assert_eq!(v.plan.gpu, None);
        e.gpus = Some(vec![lume_gpu(true)]);
        let sequoia = reduce(
            &initial(&e),
            &WizardAction::ChooseImage {
                image_ref: "ghcr.io/trycua/macos:15".into(),
            },
            &e,
        );
        let row = view(&sequoia, &e).gpu.expect("sequoia still shows the row");
        assert!(!row.enabled && !row.on);
        assert_eq!(
            row.reason.as_deref(),
            Some("Not available for macOS Sequoia 15")
        );
        let switched = reduce(&sequoia, &WizardAction::SetGpu { on: true }, &e);
        assert_eq!(view(&switched, &e).plan.gpu, None);
        let tahoe = reduce(
            &sequoia,
            &WizardAction::ChooseImage {
                image_ref: "ghcr.io/trycua/macos:26".into(),
            },
            &e,
        );
        assert!(view(&tahoe, &e).gpu.unwrap().enabled);
        e.gpus = Some(vec![lume_gpu(false)]);
        let row = view(&sequoia, &e).gpu.unwrap();
        assert_eq!(
            row.reason.as_deref(),
            Some("Needs a Mac with Apple silicon")
        );
        e.gpus = Some(vec![lume_gpu(true)]);
        let custom = reduce(
            &sequoia,
            &WizardAction::SetImageText {
                text: "ghcr.io/me/macos:15".into(),
            },
            &e,
        );
        let row = view(&custom, &e).gpu.unwrap();
        assert!(row.enabled && row.reason.is_none());
    }

    fn vol(gb: u64, name: &str) -> StorageVolume {
        StorageVolume {
            available_bytes: gb * GIB,
            total_bytes: 500 * GIB,
            name: name.into(),
        }
    }

    /// This Mac: 212 GB free on the startup disk, 40 GB in Colima.
    fn storage_env() -> WizardEnv {
        WizardEnv {
            local_backends: None,
            storage: Some(LocalStorage {
                reserve_bytes: 5 * GIB,
                lume: Some(vol(212, "Macintosh HD")),
                qemu: Some(vol(212, "Macintosh HD")),
                container: Some(vol(40, "Colima")),
                pulled: vec![],
                linux_runtime_download_bytes: 0,
            }),
            ..env()
        }
    }

    /// A Mac as the app sees it after its probes: runtimes and free space
    /// read, nothing pulled yet.
    fn probed_mac(free_gb: u64, arch: &str) -> WizardEnv {
        WizardEnv {
            local_backends: Some(vec!["lume".into(), "managed".into()]),
            host_arch: Some(arch.into()),
            storage: Some(LocalStorage {
                reserve_bytes: 5 * GIB,
                lume: Some(vol(free_gb, "Macintosh HD")),
                qemu: Some(vol(free_gb, "Macintosh HD")),
                container: Some(vol(free_gb.min(60), "Colima")),
                pulled: vec![],
                linux_runtime_download_bytes: 480 << 20,
            }),
            ..env()
        }
    }

    fn offer_ids(env: &WizardEnv, os: SpaceOs) -> Vec<String> {
        first_space_offers(env, os)
            .into_iter()
            .map(|o| o.id)
            .collect()
    }

    #[test]
    fn a_mac_with_room_offers_linux_then_macos_with_real_sizes() {
        let offers = first_space_offers(&probed_mac(200, "arm64"), SpaceOs::Macos);
        let ids: Vec<&str> = offers.iter().map(|o| o.id.as_str()).collect();
        assert_eq!(ids, ["linux", "macos"]);
        assert!(offers.iter().all(|o| o.blocked.is_none()));
        let mac = &offers[1];
        assert_eq!(mac.image, "ghcr.io/trycua/macos:26");
        // The catalog's arm64 download, as the wizard words sizes.
        let download = find_image(&mac.image)
            .and_then(|i| platform_size(&i, Some("arm64")).map(|p| p.download))
            .unwrap();
        assert_eq!(mac.size, Some(format!("{} download", size_text(download))));
        assert_eq!(mac.time, "10 to 30 min the first time");
        assert_eq!(mac.args.on, "local");
        assert_eq!(offers[0].time, "about 2 min");
    }

    #[test]
    fn a_mac_without_room_for_the_macos_download_offers_linux_only() {
        // About 23 GB free: room for the download alone, not for the
        // download plus the unpacked image plus the reserve.
        assert_eq!(
            offer_ids(&probed_mac(23, "arm64"), SpaceOs::Macos),
            ["linux"]
        );
        assert_eq!(
            offer_ids(&probed_mac(40, "arm64"), SpaceOs::Macos),
            ["linux"]
        );
        // The need is the catalog's download plus unpacked, plus the reserve.
        let mac = find_image("ghcr.io/trycua/macos:26").unwrap();
        let p = platform_size(&mac, Some("arm64")).unwrap();
        let need_gb = (p.download + p.unpacked + 5 * GIB).div_ceil(GIB);
        assert_eq!(
            offer_ids(&probed_mac(need_gb - 1, "arm64"), SpaceOs::Macos),
            ["linux"]
        );
        assert_eq!(
            offer_ids(&probed_mac(need_gb + 1, "arm64"), SpaceOs::Macos),
            ["linux", "macos"]
        );
        // Already pulled: only the reserve is needed, and it says so.
        let mut e = probed_mac(20, "arm64");
        e.storage.as_mut().unwrap().pulled = vec!["ghcr.io/trycua/macos:26".into()];
        let offers = first_space_offers(&e, SpaceOs::Macos);
        assert_eq!(offers[1].size.as_deref(), Some("Already downloaded"));
        assert_eq!(offers[1].time, "a few minutes");
    }

    #[test]
    fn an_intel_mac_offers_linux_and_omarchy_only_where_a_vm_runtime_is_ready() {
        // No QEMU: Linux only (no macOS on Intel, no Omarchy without a VM).
        assert_eq!(
            offer_ids(&probed_mac(500, "x86_64"), SpaceOs::Macos),
            ["linux"]
        );
        let mut e = probed_mac(500, "amd64");
        e.local_backends = Some(vec!["qemu".into(), "managed".into()]);
        assert_eq!(offer_ids(&e, SpaceOs::Macos), ["linux", "omarchy"]);
        // The wizard itself refuses a macOS VM there, in plain words.
        let s = reduce(
            &initial(&e),
            &WizardAction::ChooseImage {
                image_ref: "ghcr.io/trycua/macos:26".into(),
            },
            &e,
        );
        let v = view_on(&s, &e, SpaceOs::Macos);
        assert!(!v.can_continue);
        assert_eq!(
            v.placement_error.as_deref(),
            Some(MACOS_NEEDS_APPLE_SILICON)
        );
    }

    #[test]
    fn an_amd64_linux_pc_with_kvm_offers_linux_then_omarchy() {
        let e = WizardEnv {
            local_backends: Some(vec!["qemu".into(), "docker".into()]),
            host_arch: Some("amd64".into()),
            storage: Some(LocalStorage {
                reserve_bytes: 5 * GIB,
                lume: None,
                qemu: Some(vol(100, "/")),
                container: Some(vol(100, "/")),
                pulled: vec![],
                linux_runtime_download_bytes: 0,
            }),
            ..env()
        };
        let offers = first_space_offers(&e, SpaceOs::Linux);
        let ids: Vec<&str> = offers.iter().map(|o| o.id.as_str()).collect();
        assert_eq!(ids, ["linux", "omarchy"]);
        // The Linux Space Home creates for a new agent is the slim tier, which the daemon
        // keeps ready at the same size (Warm start; `cua_daemon::local::warm_pools_image`
        // asserts the same reference), so a change to either must change both.
        assert_eq!(offers[0].image, "ghcr.io/trycua/linux:24.04-slim");
        assert_eq!(offers[0].os, SpaceOs::Linux);
        assert_eq!(
            (offers[0].args.cpus, offers[0].args.memory_mb),
            (Some(2), Some(4096))
        );
        assert_eq!(offers[0].args.image, "ghcr.io/trycua/linux:24.04-slim");
        let o = &offers[1];
        assert_eq!(o.image, "ghcr.io/trycua/omarchy:edge");
        assert_eq!(o.os, SpaceOs::Linux);
        assert!(o.size.as_deref().is_some_and(|s| s.ends_with(" download")));
        assert_eq!(o.args.kind, SpaceKind::Vm);
        // No room for Omarchy's disk: hidden.
        let mut tight = e.clone();
        tight.storage.as_mut().unwrap().qemu = Some(vol(3, "/"));
        assert_eq!(offer_ids(&tight, SpaceOs::Linux), ["linux"]);
        // An arm64 Linux PC: no Omarchy (amd64 only), no macOS.
        let arm = WizardEnv {
            host_arch: Some("aarch64".into()),
            ..e
        };
        assert_eq!(offer_ids(&arm, SpaceOs::Linux), ["linux"]);
    }

    /// A Mac hosts macOS guests up to its own version. The Mac app runs only
    /// on macOS versions at or above every macOS the catalog offers, so any
    /// Mac that runs the app can host the offered macOS: no version check is
    /// needed in the offer. This guards that: raising the catalog's macOS
    /// past the app's minimum needs a host-version check first.
    #[test]
    fn every_offered_macos_runs_on_every_mac_the_app_runs_on() {
        let plist = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../../apps/cua-spaces-macos/Support/Info.plist");
        let Ok(text) = std::fs::read_to_string(&plist) else {
            return; // a published crate without the app's sources
        };
        let min = text
            .split("<key>LSMinimumSystemVersion</key>")
            .nth(1)
            .and_then(|r| r.split("<string>").nth(1))
            .and_then(|r| r.split(['.', '<']).next())
            .and_then(|m| m.trim().parse::<u32>().ok())
            .expect("the app's Info.plist names its minimum macOS");
        for i in catalog().images.iter().filter(|i| i.os == SpaceOs::Macos) {
            let major: u32 = i
                .image_ref
                .rsplit(':')
                .next()
                .and_then(|t| t.split(['-', '.']).next())
                .and_then(|m| m.parse().ok())
                .unwrap_or_else(|| panic!("{} names its macOS version", i.image_ref));
            assert!(
                major <= min,
                "{} is macOS {major}, newer than the app's minimum macOS {min}",
                i.image_ref
            );
        }
    }

    #[test]
    fn nothing_but_linux_is_offered_before_the_probes_answer() {
        // Runtimes or free space not read yet: no guess at a 24 GB macOS.
        let mut e = probed_mac(500, "arm64");
        e.storage = None;
        assert_eq!(offer_ids(&e, SpaceOs::Macos), ["linux"]);
        let mut e = probed_mac(500, "arm64");
        e.local_backends = None;
        assert_eq!(offer_ids(&e, SpaceOs::Macos), ["linux"]);
        // Linux is always offered, with why when it can't be made.
        let none = WizardEnv {
            local_available: false,
            local_reason: Some("No local runtime found.".into()),
            ..probed_mac(500, "arm64")
        };
        let offers = first_space_offers(&none, SpaceOs::Macos);
        assert_eq!(offers.len(), 1);
        assert_eq!(
            offers[0].blocked.as_deref(),
            Some("No local runtime found.")
        );
    }

    #[test]
    fn windows_on_a_mac_is_the_image_built_here_and_server_is_refused_in_words() {
        let e = env();
        let s = reduce(
            &initial(&e),
            &WizardAction::ChooseOs {
                os: SpaceOs::Windows,
            },
            &e,
        );
        // Apple silicon: the Windows tile is offered, and its image is Windows
        // 11 (ARM64, built here), not the x64 Server image.
        let mac = view_on(&s, &e, SpaceOs::Macos);
        let tile = mac.os_tiles.iter().find(|t| t.id == "windows").unwrap();
        assert!(tile.enabled && tile.title == "Windows", "{tile:?}");
        assert_eq!(mac.image.image_ref, "ghcr.io/trycua/windows:11");
        // Server 2022 is x64: refused with the reason and the way out.
        let server = reduce(
            &s,
            &WizardAction::ChooseImage {
                image_ref: "ghcr.io/trycua/windows:2022".into(),
            },
            &e,
        );
        let v = view_on(&server, &e, SpaceOs::Macos);
        assert!(!v.can_continue);
        assert!(
            v.placement_error
                .as_deref()
                .is_some_and(|m| m.contains("Choose Windows 11")),
            "{:?}",
            v.placement_error
        );
        // A Mac whose processor is not known cannot pick a build: greyed out
        // with why, never "coming soon".
        let unknown = WizardEnv {
            host_arch: None,
            ..env()
        };
        let u = reduce(
            &initial(&unknown),
            &WizardAction::ChooseOs {
                os: SpaceOs::Windows,
            },
            &unknown,
        );
        let mac = view_on(&u, &unknown, SpaceOs::Macos);
        let tile = mac.os_tiles.iter().find(|t| t.id == "windows").unwrap();
        assert!(!tile.enabled && tile.title == "Windows", "{tile:?}");
        assert_eq!(tile.detail, WINDOWS_MAC_ARCH_UNKNOWN);
        assert!(!mac.can_continue);
        // QEMU not ready on a Mac that has a build: Continue waits with the
        // reason, and the tile stays selectable.
        let no_qemu = WizardEnv {
            local_backends: Some(vec!["container".into()]),
            ..env()
        };
        let q = reduce(
            &initial(&no_qemu),
            &WizardAction::ChooseOs {
                os: SpaceOs::Windows,
            },
            &no_qemu,
        );
        let v = view_on(&q, &no_qemu, SpaceOs::Macos);
        assert!(v.os_tiles.iter().any(|t| t.id == "windows" && t.enabled));
        assert!(!v.can_continue);
        assert!(
            v.placement_error
                .as_deref()
                .is_some_and(|m| m.starts_with("Needs QEMU")),
            "{:?}",
            v.placement_error
        );
        let ready = WizardEnv {
            local_backends: Some(vec!["qemu".into()]),
            ..env()
        };
        let r = reduce(
            &initial(&ready),
            &WizardAction::ChooseOs {
                os: SpaceOs::Windows,
            },
            &ready,
        );
        assert!(view_on(&r, &ready, SpaceOs::Macos).can_continue);
        let win = view_on(&s, &e, SpaceOs::Windows);
        let tile = win.os_tiles.iter().find(|t| t.id == "windows").unwrap();
        assert_eq!(tile.title, "Windows");
    }

    /// Continue is judged for the system the shell runs on: on a Windows PC
    /// the Windows image advances the wizard (judged as a Mac it silently
    /// stayed on the first step), and on a Mac it still does not.
    #[test]
    fn continue_advances_a_windows_image_on_a_windows_pc() {
        let e = WizardEnv {
            local_backends: Some(vec!["qemu".into()]),
            ..env()
        };
        let s = reduce_on(
            &initial(&e),
            &WizardAction::ChooseImage {
                image_ref: "ghcr.io/trycua/windows:2022".into(),
            },
            &e,
            SpaceOs::Windows,
        );
        let s = reduce_on(
            &s,
            &WizardAction::ChoosePlacement { on: "local".into() },
            &e,
            SpaceOs::Windows,
        );
        assert!(view_on(&s, &e, SpaceOs::Windows).can_continue);
        let next = |os| reduce_on(&s, &WizardAction::Next, &e, os).step;
        assert_eq!(next(SpaceOs::Windows), 1);
        assert_eq!(next(SpaceOs::Macos), 0);
    }

    /// A Windows VM runs on QEMU, which the app never installs: on a PC
    /// without it (or before the doctor answered) the Windows image is not
    /// offered here, so nothing downloads gigabytes only to fail.
    #[test]
    fn a_windows_vm_needs_qemu_ready_here() {
        let image = "ghcr.io/trycua/windows:2022";
        let blocked = |e: &WizardEnv| {
            let s = reduce(
                &initial(e),
                &WizardAction::ChooseImage {
                    image_ref: image.into(),
                },
                e,
            );
            let s = reduce(&s, &WizardAction::ChoosePlacement { on: "local".into() }, e);
            let v = view_on(&s, e, SpaceOs::Windows);
            assert_eq!(v.image.image_ref, image);
            (!v.can_continue).then(|| v.placement_error.unwrap_or_default())
        };
        let unknown = WizardEnv {
            local_backends: None,
            ..env()
        };
        assert_eq!(blocked(&unknown).as_deref(), Some(WINDOWS_QEMU_MISSING));
        // Docker Desktop is up, QEMU is not: the doctor's reason.
        let docker_only = WizardEnv {
            local_backends: Some(vec!["container".into()]),
            local_details: Some(
                [(
                    "qemu".to_string(),
                    "QEMU not found; missing: qemu-system-x86_64 / qemu-img".to_string(),
                )]
                .into(),
            ),
            ..env()
        };
        assert_eq!(blocked(&docker_only).as_deref(), Some(WINDOWS_QEMU_MISSING));
        // A Linux container is still offered with the same env.
        let linux = reduce(
            &initial(&unknown),
            &WizardAction::ChooseImage {
                image_ref: "ghcr.io/trycua/linux:24.04".into(),
            },
            &unknown,
        );
        assert!(view_on(&linux, &unknown, SpaceOs::Windows).can_continue);
        // QEMU ready: Windows is offered.
        let qemu = WizardEnv {
            local_backends: Some(vec!["qemu".into()]),
            ..env()
        };
        assert_eq!(blocked(&qemu), None);
    }

    /// A container image on a Mac whose container engine is not ready says
    /// why (the runtime doctor's detail), not only that it cannot.
    #[test]
    fn a_local_engine_that_is_not_ready_says_why() {
        let image = "ghcr.io/trycua/linux:24.04";
        let mut e = WizardEnv {
            local_backends: Some(vec!["lume".into(), "qemu".into()]),
            ..env()
        };
        let s = reduce(
            &initial(&e),
            &WizardAction::ChooseImage {
                image_ref: image.into(),
            },
            &e,
        );
        let plain = view(&s, &e).placement_error;
        assert_eq!(
            plain.as_deref(),
            Some("This Mac cannot run container Spaces."),
            "{plain:?}"
        );
        e.local_details = Some(
            [(
                "container".to_string(),
                "Docker isn't running; missing: a running container engine; setup would: boot \
                 the managed cua-runtime VM"
                    .to_string(),
            )]
            .into(),
        );
        assert_eq!(
            view(&s, &e).placement_error.as_deref(),
            Some(
                "This Mac cannot run container Spaces: Docker isn't running; missing: a running \
                 container engine."
            )
        );
    }

    #[test]
    fn plain_words_first_and_the_engine_as_a_developer_names_it() {
        assert_eq!(
            LocalEngine::Container.label_on(SpaceOs::Windows),
            "Linux, on this PC"
        );
        assert_eq!(duration_text(190.0), "About 3 minutes");
        assert_eq!(duration_text(200.0), "About 3 minutes");
        assert_eq!(duration_text(30.0), "Under a minute");
        assert_eq!(duration_text(100.0), "About 2 minutes");
    }

    fn on(image_ref: &str, e: &WizardEnv) -> WizardState {
        let s = reduce(
            &initial(e),
            &WizardAction::ChooseImage {
                image_ref: image_ref.into(),
            },
            e,
        );
        reduce(&s, &WizardAction::Next, e)
    }

    fn facts(v: &WizardView) -> Vec<(String, String)> {
        v.resource_facts
            .iter()
            .map(|f| (f.label.clone(), f.value.clone()))
            .collect()
    }

    fn sizes(image_ref: &str, arch: &str) -> PlatformSize {
        let i = find_image(image_ref).unwrap();
        platform_size(&i, Some(arch)).unwrap().clone()
    }

    #[test]
    fn sizes_read_like_finder() {
        assert_eq!(size_text(560 << 20), "560 MB");
        assert_eq!(size_text(1012 << 20), "1.0 GB");
        assert_eq!(size_text(1_288_490_189), "1.2 GB");
        assert_eq!(size_text(150 * GIB), "150 GB");
        assert_eq!(size_text(9 * GIB + GIB / 2), "9.5 GB");
        assert_eq!(arch_label("arm64"), "ARM");
        assert_eq!(arch_label("x86_64"), "x64");
    }

    #[test]
    fn every_offered_image_has_sizes() {
        // A local build has no published size: it is measured on first use.
        for i in picker_images().iter().filter(|i| i.local_build.is_none()) {
            let s = i
                .sizes
                .as_ref()
                .unwrap_or_else(|| panic!("{} has no sizes", i.image_ref));
            assert!(
                !s.platforms.is_empty() && !i.arch.is_empty(),
                "{}",
                i.image_ref
            );
        }
    }

    #[test]
    fn container_footprint_includes_unpacked_image_and_writable_copy() {
        let e = storage_env();
        let s = on("ghcr.io/trycua/linux:24.04", &e);
        let p = sizes("ghcr.io/trycua/linux:24.04", "arm64");
        let v = view(&s, &e);
        assert_eq!(
            v.resource_facts[2].value,
            format!(
                "{} initially; grows with use (download {})",
                size_range_text(p.unpacked, p.unpacked + p.disk + p.download),
                size_text(p.download)
            )
        );
    }

    #[test]
    fn first_linux_runtime_is_shared_and_included_in_summary() {
        let mut e = storage_env();
        e.storage.as_mut().unwrap().linux_runtime_download_bytes = 455 << 20;
        let s = on("ghcr.io/trycua/linux:24.04", &e);
        let v = view(&s, &e);
        let p = sizes("ghcr.io/trycua/linux:24.04", "arm64");
        assert!(v.resource_facts.iter().all(|f| f.label != "Linux runtime"));
        assert!(v.summary.iter().all(|f| f.label != "Linux runtime"));
        assert_eq!(v.summary.iter().filter(|f| f.label == "Disk").count(), 1);
        assert!(v.resource_facts.iter().any(|f| {
            f.label == "Disk"
                && f.value
                    .contains("includes 455 MB one-time Linux runtime download")
        }));
        // The Summary shows one short line; the full breakdown is its tooltip.
        let disk = v.summary.iter().find(|f| f.label == "Disk").unwrap();
        let (low, high) = container_footprint(&p, 455 << 20);
        assert_eq!(
            disk.value,
            format!(
                "About {}\u{2013}{} GB",
                low.div_ceil(GIB),
                high.div_ceil(GIB)
            )
        );
        assert!(
            disk.help
                .as_deref()
                .unwrap()
                .contains("includes 455 MB one-time Linux runtime download")
        );
        e.storage.as_mut().unwrap().linux_runtime_download_bytes = 0;
        assert!(!view(&s, &e).summary.iter().any(|f| {
            f.value.contains("one-time Linux runtime download")
                || f.help
                    .as_deref()
                    .is_some_and(|h| h.contains("one-time Linux runtime download"))
        }));
        let mac = on("ghcr.io/trycua/macos:15", &e);
        e.storage.as_mut().unwrap().linux_runtime_download_bytes = 455 << 20;
        assert!(
            !view(&mac, &e)
                .summary
                .iter()
                .any(|f| f.value.contains("one-time Linux runtime download"))
        );
        assert!(
            view(&mac, &e)
                .summary
                .iter()
                .all(|f| f.label != "Download" && f.label != "Disk")
        );
        let mut remote = s;
        remote.placement = Location::Yours;
        assert!(
            !view(&remote, &with_cloud(&e))
                .resource_facts
                .iter()
                .any(|f| f.value.contains("one-time Linux runtime download"))
        );
    }

    #[test]
    fn runtime_is_disclosed_without_catalog_sizes() {
        let mut e = storage_env();
        e.storage.as_mut().unwrap().linux_runtime_download_bytes = 455 << 20;
        let s = on("ghcr.io/trycua/linux:24.04", &e);
        let mut image = image_of(&s);
        image.sizes = None;
        let disk = disk_view(&s, &image, &e, SpaceOs::Linux);
        assert_eq!(disk.facts.iter().filter(|f| f.id == "disk").count(), 1);
        assert!(disk.facts.iter().any(|f| {
            f.id == "disk"
                && f.value
                    .contains("includes 455 MB one-time Linux runtime download")
        }));
    }

    #[test]
    fn a_container_shows_its_size_and_the_engines_room() {
        let e = storage_env();
        let s = on("ghcr.io/trycua/linux:24.04", &e);
        let v = view(&s, &e);
        let p = sizes("ghcr.io/trycua/linux:24.04", "arm64");
        assert!(!v.disk_editable);
        assert_eq!(
            facts(&v),
            [
                ("Kind".into(), "Container".into()),
                ("Architecture".into(), "ARM".into()),
                (
                    "Disk".into(),
                    format!(
                        "{} initially; grows with use (download {})",
                        size_range_text(p.unpacked, p.unpacked + p.disk + p.download),
                        size_text(p.download)
                    )
                ),
                ("Available".into(), "40 GB on Colima".into()),
            ]
        );
        assert!(v.resource_facts.iter().all(|f| f.symbol.is_none()));
        assert!(v.can_continue && v.resources_error.is_none());
        assert_eq!(v.plan.disk_gb, None);
        // Pulled already: nothing to download.
        let mut pulled = e.clone();
        pulled.storage.as_mut().unwrap().pulled = vec!["ghcr.io/trycua/linux:24.04".into()];
        let v = view(&s, &pulled);
        assert_eq!(
            v.resource_facts[2].value,
            format!(
                "{} initially; grows with use",
                size_range_text(p.unpacked, p.unpacked + p.disk + p.download)
            )
        );
    }

    #[test]
    fn a_space_that_does_not_fit_blocks_continue() {
        let mut e = storage_env();
        e.storage.as_mut().unwrap().container = Some(vol(3, "Colima"));
        let s = on("ghcr.io/trycua/linux:24.04", &e);
        let v = view(&s, &e);
        let p = sizes("ghcr.io/trycua/linux:24.04", "arm64");
        assert_eq!(
            v.resources_error,
            Some(format!(
                "Not enough space on Colima: needs {}, 3.0 GB available.",
                size_text(p.download + p.unpacked + 5 * GIB)
            ))
        );
        assert!(!v.can_continue);
        assert_eq!(reduce(&s, &WizardAction::Next, &e).step, 1);
        // Pulled, it needs nothing new.
        e.storage.as_mut().unwrap().pulled = vec!["ghcr.io/trycua/linux:24.04".into()];
        assert!(view(&s, &e).can_continue);
        let mut mac = storage_env();
        mac.storage.as_mut().unwrap().lume = Some(vol(20, "Macintosh HD"));
        let sequoia = on("ghcr.io/trycua/macos:15", &mac);
        let v = view(&sequoia, &mac);
        let p = sizes("ghcr.io/trycua/macos:15", "arm64");
        assert_eq!(
            v.resources_error,
            Some(format!(
                "Not enough space on Macintosh HD: needs {}, 20 GB available.",
                size_text(p.download + p.unpacked + 5 * GIB)
            ))
        );
        assert!(!v.can_continue);
        mac.storage.as_mut().unwrap().lume = Some(vol(60, "Macintosh HD"));
        assert!(view(&sequoia, &mac).can_continue);
        mac.storage.as_mut().unwrap().lume = Some(vol(20, "Macintosh HD"));
        mac.storage.as_mut().unwrap().pulled = vec!["ghcr.io/trycua/macos:15".into()];
        assert!(view(&sequoia, &mac).can_continue);
    }

    #[test]
    fn a_linux_vm_disk_grows_with_the_slider() {
        let e = WizardEnv {
            local_backends: Some(vec!["qemu".into()]),
            ..storage_env()
        };
        let mut s = on("ghcr.io/trycua/linux:24.04-disk", &e);
        let v = view(&s, &e);
        let p = sizes("ghcr.io/trycua/linux:24.04-disk", "arm64");
        let min = p.disk.div_ceil(GIB) as u32;
        assert!(v.disk_editable);
        assert_eq!((v.min_disk_gb, v.max_disk_gb, v.disk_gb), (min, 500, min));
        assert_eq!(
            v.fields.iter().map(|f| f.id.as_str()).collect::<Vec<_>>(),
            ["cpus", "memory", "disk"]
        );
        assert_eq!(
            facts(&v),
            [
                ("Kind".into(), "Virtual machine".into()),
                ("Architecture".into(), "ARM".into()),
                ("Download".into(), size_text(p.download)),
                ("Available".into(), "212 GB on Macintosh HD".into()),
            ]
        );
        assert_eq!(v.plan.disk_gb, None, "the image's size is not asked for");
        let note = v.disk_note.clone().unwrap();
        assert!(
            note.starts_with("Uses about ")
                && note.ends_with(&format!("up to {min} GB as the Space fills it.")),
            "{note}"
        );
        assert!(v.disk_reset_label.is_none());
        assert!(v.disk_help.unwrap().contains(&format!("{min} GB")));
        s = reduce(&s, &WizardAction::SetDisk { disk_gb: 64 }, &e);
        let resized = view(&s, &e);
        assert!(
            resized
                .disk_note
                .unwrap()
                .starts_with("The disk will be resized to 64 GB after downloading. Uses about ")
        );
        assert_eq!(resized.disk_reset_label.as_deref(), Some("Reset"));
        assert_eq!(
            view(&reduce(&s, &WizardAction::ResetDisk, &e), &e).disk_gb,
            min,
            "Reset goes back to the image's disk"
        );
        let v = view(&s, &e);
        assert_eq!((v.disk_gb, v.disk_text.as_str()), (64, "64 GB"));
        assert_eq!(create_args(&v.plan).disk_gb, Some(64));
        s = reduce(&s, &WizardAction::SetDisk { disk_gb: 1 }, &e);
        assert_eq!(view(&s, &e).disk_gb, min, "never below the image");
        s = reduce(&s, &WizardAction::SetDisk { disk_gb: 9000 }, &e);
        assert_eq!(view(&s, &e).disk_gb, 500, "never above the volume");
        let summary = view(
            &reduce(
                &reduce(&s, &WizardAction::Next, &e),
                &WizardAction::Next,
                &e,
            ),
            &e,
        )
        .summary;
        assert!(
            summary
                .iter()
                .any(|f| f.label == "Resources" && f.value == "2 cores, 4 GB memory, 500 GB disk"),
            "{summary:?}"
        );
        // Another image starts from its own size; the cloud sizes its own.
        let other = reduce(&s, &WizardAction::Back, &e);
        let other = reduce(
            &other,
            &WizardAction::ChooseImage {
                image_ref: "ghcr.io/trycua/linux:24.04-slim-disk".into(),
            },
            &e,
        );
        assert_eq!(other.disk_gb, None);
        let cloud = in_cloud(&s);
        let v = view(&cloud, &with_cloud(&e));
        assert!(!v.disk_editable && v.plan.disk_gb.is_none());
        assert_eq!(
            facts(&v),
            [
                ("Kind".into(), "Virtual machine".into()),
                ("Deletes itself".into(), "After 8 hours".into()),
            ]
        );
    }

    #[test]
    fn macos_grows_through_lume_and_windows_keeps_its_disk() {
        let e = storage_env();
        let v = view(&on("ghcr.io/trycua/macos:26", &e), &e);
        assert!(v.disk_editable);
        assert_eq!(v.min_disk_gb, 150);
        assert_eq!(
            v.resource_facts.last().unwrap().value,
            "212 GB on Macintosh HD"
        );
        let w = view(&on("ghcr.io/trycua/windows:2022", &e), &e);
        let p = sizes("ghcr.io/trycua/windows:2022", "amd64");
        assert!(!w.disk_editable);
        assert!(w.fields.iter().all(|f| f.id != "disk"));
        assert!(facts(&w).contains(&(
            "Disk".into(),
            format!("{} (download {})", size_text(p.disk), size_text(p.download))
        )));
    }

    #[test]
    fn windows_and_linux_shells_name_their_own_machine() {
        let e = storage_env();
        let s = on("ghcr.io/trycua/omarchy:edge", &e);
        let summary_on = |os| {
            let step = |st: &WizardState| reduce(st, &WizardAction::Next, &e);
            view_on(&step(&step(&s)), &e, os).summary
        };
        let value = |facts: &[Fact], label: &str| {
            facts
                .iter()
                .find(|f| f.label == label)
                .map(|f| f.value.clone())
        };
        // macOS is unchanged: view_on(.., Macos) is view.
        assert_eq!(view_on(&s, &e, SpaceOs::Macos), view(&s, &e));
        assert_eq!(placement_options(&s, &e)[0].label, "This Mac");
        for (os, here, lower) in [
            (SpaceOs::Windows, "This PC", "this PC"),
            (SpaceOs::Linux, "This computer", "this computer"),
        ] {
            let local = &placement_options_on(&s, &e, os)[0];
            assert_eq!(local.label, here);
            assert!(!local.detail.contains("Mac"), "{}", local.detail);
            let v = view_on(&s, &e, os);
            let arch = v.resource_facts.iter().find(|f| f.id == "arch").unwrap();
            assert_eq!(arch.value, "x64");
            assert_eq!(
                arch.help.as_deref(),
                Some(
                    format!(
                        "Emulated on {lower}\u{2019}s arm64 processor. Performance may be degraded."
                    )
                    .as_str()
                )
            );
            let summary = summary_on(os);
            assert_eq!(value(&summary, "Runs on").as_deref(), Some(here));
            assert_eq!(
                value(&summary, "Architecture").as_deref(),
                Some("x64 (emulated)")
            );
            for f in &summary {
                assert!(
                    !f.value.contains("this Mac") && !f.value.contains("This Mac"),
                    "{}",
                    f.value
                );
            }
        }
        // An x64 PC running an x64 image: no warning, "x64".
        let pc = WizardEnv {
            host_arch: Some("amd64".into()),
            ..e.clone()
        };
        let v = view_on(&s, &pc, SpaceOs::Windows);
        let arch = v.resource_facts.iter().find(|f| f.id == "arch").unwrap();
        assert_eq!((arch.value.as_str(), arch.help.as_deref()), ("x64", None));
    }

    #[test]
    fn an_image_without_a_build_for_this_mac_warns_it_is_emulated() {
        let e = storage_env();
        let s = on("ghcr.io/trycua/omarchy:edge", &e);
        let v = view(&s, &e);
        let arch = v.resource_facts.iter().find(|f| f.id == "arch").unwrap();
        assert_eq!(arch.value, "x64");
        assert_eq!(arch.symbol.as_deref(), Some("exclamationmark.triangle"));
        assert_eq!(
            arch.help.as_deref(),
            Some("Emulated on this Mac\u{2019}s ARM processor. Performance may be degraded.")
        );
        let summary = view(
            &reduce(
                &reduce(&s, &WizardAction::Next, &e),
                &WizardAction::Next,
                &e,
            ),
            &e,
        )
        .summary;
        let a = summary.iter().find(|f| f.label == "Architecture").unwrap();
        assert_eq!(a.value, "x64 (emulated)");
        // No warning in your cloud, or on an x64 Mac.
        let cloud = in_cloud(&s);
        assert!(
            view(&cloud, &with_cloud(&e))
                .resource_facts
                .iter()
                .all(|f| f.symbol.is_none())
        );
        let intel = WizardEnv {
            host_arch: Some("amd64".into()),
            ..e.clone()
        };
        assert!(
            view(&s, &intel)
                .resource_facts
                .iter()
                .all(|f| f.symbol.is_none())
        );
        // A custom ref: no sizes, no architecture, only the room.
        let custom = reduce(
            &initial(&e),
            &WizardAction::SetImageText {
                text: "ghcr.io/acme/desktop:1".into(),
            },
            &e,
        );
        let v = view(&reduce(&custom, &WizardAction::Next, &e), &e);
        assert_eq!(
            facts(&v),
            [
                ("Kind".into(), "Container".into()),
                ("Available".into(), "40 GB on Colima".into()),
            ]
        );
    }

    #[test]
    fn catalog_is_the_shared_image_list() {
        let images = picker_images();
        assert!(
            images
                .iter()
                .all(|i| i.published || i.local_build.is_some())
        );
        assert_eq!(images[0].image_ref, "ghcr.io/trycua/linux:24.04");
        assert!(picker_groups().iter().all(|g| !g.images.is_empty()));
    }

    #[test]
    fn runtimes_follow_the_image() {
        let linux = find_image("ghcr.io/trycua/linux:24.04").unwrap();
        assert_eq!(
            runtime_options(&linux, Location::Local),
            [Runtime::Auto, Runtime::Gvisor, Runtime::Runc]
        );
        let kinds = kind_options(&linux, Location::Local);
        assert_eq!(kinds.len(), 2);
        assert_eq!(kinds[1].image.image_ref, "ghcr.io/trycua/linux:24.04-disk");
    }

    #[test]
    fn walks_to_a_local_plan() {
        let e = env();
        let mut s = initial(&e);
        for a in [
            WizardAction::Next,
            WizardAction::SetCpus { cpus: 4 },
            WizardAction::Next,
            WizardAction::SetName {
                name: "Bad Name".into(),
            },
        ] {
            s = reduce(&s, &a, &e);
        }
        assert!(view(&s, &e).name_invalid);
        s = reduce(&s, &WizardAction::Next, &e);
        assert_eq!(s.step, 2, "an invalid name blocks Continue");
        s = reduce(
            &s,
            &WizardAction::SetName {
                name: "demo".into(),
            },
            &e,
        );
        s = reduce(&s, &WizardAction::Next, &e);
        let v = view(&s, &e);
        assert_eq!(v.primary_label, "Create Space");
        let args = create_args(&v.plan);
        assert_eq!(args.on, "local");
        assert_eq!(args.cpus, Some(4));
        assert_eq!(args.memory_mb, Some(4096));
        assert_eq!(args.name.as_deref(), Some("demo"));
    }

    /// AWS, connected: Linux and its slim tier run on small machines;
    /// Windows and macOS do not.
    fn aws() -> ConnectedCloud {
        let offer =
            |image: &str, supported: bool, machine: &str, usd: f64, reason: &str| CloudOffer {
                image: image.into(),
                kind: "container".into(),
                supported,
                reason: reason.into(),
                machine_type: machine.into(),
                usd_per_hour: usd,
            };
        ConnectedCloud {
            name: "aws".into(),
            title: "AWS".into(),
            label: "AWS \u{b7} us-west-2".into(),
            is_default: false,
            ttl_hours: 8,
            offers: vec![
                offer("linux", true, "t4g.medium", 0.0368, ""),
                offer("linux-slim", true, "t4g.small", 0.0184, ""),
                offer(
                    "linux-vm",
                    false,
                    "",
                    0.0,
                    "Linux VMs need a nested-virtualization machine; not offered yet.",
                ),
                offer(
                    "windows",
                    false,
                    "",
                    0.0,
                    "Windows on AWS is not offered yet.",
                ),
                offer(
                    "macos",
                    false,
                    "",
                    0.0,
                    "macOS on AWS: EC2 Mac, 24 h minimum; not offered.",
                ),
            ],
        }
    }

    #[test]
    fn a_linked_cloud_is_in_run_on() {
        let e = WizardEnv {
            clouds: vec![aws()],
            ..env()
        };
        let v = view(&initial(&e), &e);
        assert_eq!(
            menu(&v).last().map(String::as_str),
            Some("aws [clouds] AWS \u{b7} us-west-2"),
            "a fresh install lists the linked cloud"
        );
    }

    #[test]
    fn your_cloud_is_disabled_until_one_is_connected() {
        let e = env();
        let s = initial(&e);
        assert_eq!(s.placement, Location::Local);
        let v = view(&s, &e);
        let ids: Vec<&str> = v.placements.iter().map(|o| o.id.as_str()).collect();
        assert_eq!(ids, ["local"], "This Mac only: nothing connected");
        assert!(v.placements[0].selected && v.placements[0].enabled);
        assert_eq!(v.placement_id, "local");
        assert!(
            v.fields.iter().any(|f| f.id == "connect-cloud"),
            "Connect a cloud is always offered"
        );
        let picked = reduce(
            &s,
            &WizardAction::SetPlacement {
                placement: Location::Yours,
            },
            &e,
        );
        assert_eq!(picked.placement, Location::Local);
        let yours_default = WizardEnv {
            default_location: Location::Yours,
            ..e
        };
        assert_eq!(initial(&yours_default).placement, Location::Local);
    }

    #[test]
    fn a_connected_cloud_runs_what_it_offers_with_its_cost_and_lifetime() {
        let e = WizardEnv {
            clouds: vec![aws()],
            ..env()
        };
        let s = initial(&e);
        let v = view(&s, &e);
        let aws_entry = v.placements.iter().find(|o| o.id == "aws").unwrap();
        assert_eq!(aws_entry.label, "AWS \u{b7} us-west-2");
        assert_eq!(aws_entry.group, "clouds");
        assert!(aws_entry.enabled && !aws_entry.selected);
        assert_eq!(aws_entry.detail, "t4g.medium, about $0.04/hour");
        let s = reduce(&s, &WizardAction::ChoosePlacement { on: "aws".into() }, &e);
        assert_eq!(s.placement, Location::Yours);
        let v = view(&s, &e);
        assert!(v.can_continue);
        assert_eq!(v.placement_id, "aws");
        assert!(
            v.fields.iter().all(|f| f.id != "cloud"),
            "each cloud is its own entry: no second menu"
        );
        // Systems and kinds it cannot run are greyed out with why.
        let win = v.os_tiles.iter().find(|t| t.id == "windows").unwrap();
        assert!(!win.enabled);
        assert_eq!(win.title, "Windows");
        assert!(
            win.detail.starts_with("Windows on AWS is not offered yet."),
            "{}",
            win.detail
        );
        // Off a Mac, the cloud's own reason shows.
        let v_linux = view_on(&s, &e, SpaceOs::Linux);
        let win = v_linux.os_tiles.iter().find(|t| t.id == "windows").unwrap();
        assert!(!win.enabled && win.title == "Windows");
        assert!(
            win.detail
                .starts_with("Windows on AWS is not offered yet. Ask your agent to deploy the ")
        );
        assert!(
            win.detail
                .ends_with(" image on AWS and add it with cua spaces add.")
        );
        let mac = v.os_tiles.iter().find(|t| t.id == "macos").unwrap();
        assert!(!mac.enabled && mac.detail.contains("24 h minimum"));
        let vm = v.kind_tiles.iter().find(|t| t.id == "vm").unwrap();
        assert!(!vm.enabled && vm.detail.contains("nested-virtualization"));
        // The machine picks the size: no sliders, its facts and cost.
        let s1 = reduce(&s, &WizardAction::Next, &e);
        let v1 = view(&s1, &e);
        assert!(v1.fields.is_empty());
        assert_eq!(v1.price.as_deref(), Some("About $0.04/hour"));
        let facts: Vec<String> = v1
            .resource_facts
            .iter()
            .map(|f| format!("{}={}", f.id, f.value))
            .collect();
        assert_eq!(
            facts,
            [
                "kind=Container",
                "machine=t4g.medium",
                "lifetime=After 8 hours"
            ]
        );
        let summary: Vec<(String, String)> = v1
            .summary
            .iter()
            .map(|f| (f.label.clone(), f.value.clone()))
            .collect();
        assert!(summary.contains(&("Runs on".into(), "AWS \u{b7} us-west-2".into())));
        assert!(summary.contains(&("Cost".into(), "About $0.04/hour".into())));
        assert!(summary.contains(&("Deletes itself".into(), "After 8 hours".into())));
        assert!(!summary.iter().any(|(l, _)| l == "Resources"));
        // Create: on the provider's word, no size.
        let args = create_args(&v1.plan);
        assert_eq!(args.on, "aws");
        assert_eq!(
            (args.cpus, args.memory_mb, args.disk_gb),
            (None, None, None)
        );
    }

    #[test]
    fn several_clouds_are_entries_and_an_unrun_image_says_why() {
        let gcp = ConnectedCloud {
            name: "gcp".into(),
            title: "Google Cloud".into(),
            label: "Google Cloud \u{b7} cua-byoc-test".into(),
            is_default: true,
            ttl_hours: 0,
            offers: vec![CloudOffer {
                image: "linux".into(),
                kind: "container".into(),
                supported: true,
                reason: String::new(),
                machine_type: "e2-medium".into(),
                usd_per_hour: 0.0335,
            }],
        };
        let e = WizardEnv {
            default_location: Location::Yours,
            clouds: vec![aws(), gcp],
            ..env()
        };
        let s = initial(&e);
        assert_eq!(s.placement, Location::Yours);
        let v = view(&s, &e);
        assert_eq!(v.cloud.as_deref(), Some("gcp"), "the default one");
        assert_eq!(v.placement_id, "gcp");
        let clouds: Vec<&str> = v
            .placements
            .iter()
            .filter(|o| o.group == "clouds")
            .map(|o| o.id.as_str())
            .collect();
        assert_eq!(clouds, ["aws", "gcp"]);
        let s = reduce(
            &s,
            &WizardAction::ChooseCloud {
                cloud: "aws".into(),
            },
            &e,
        );
        assert_eq!(view(&s, &e).plan.cloud.as_deref(), Some("aws"));
        let s = reduce(
            &s,
            &WizardAction::ChooseCloud {
                cloud: "nope".into(),
            },
            &e,
        );
        assert_eq!(s.cloud.as_deref(), Some("aws"));
        // Google Cloud does not price the slim tier: it says so.
        let s = reduce(
            &s,
            &WizardAction::ChooseCloud {
                cloud: "gcp".into(),
            },
            &e,
        );
        let slim = catalog()
            .images
            .iter()
            .find(|i| cloud_family(i) == "linux-slim")
            .map(|i| i.image_ref.clone())
            .unwrap();
        let s = reduce(&s, &WizardAction::ChooseImage { image_ref: slim }, &e);
        let v = view(&s, &e);
        assert!(!v.can_continue);
        let err = v.placement_error.as_deref().unwrap();
        assert!(
            err.starts_with("Google Cloud does not run this image. Ask your agent to deploy the ")
        );
        assert!(err.ends_with(" image on Google Cloud and add it with cua spaces add."));
        // The same refusal comes with the line to copy: one line, one link.
        let prompt = v.placement_prompt.as_deref().unwrap();
        assert!(prompt.starts_with("Run the "), "{prompt}");
        assert!(
            prompt.ends_with(
                " image on Google Cloud and add it to my Cua Spaces: https://cua.ai/docs/agents/add-a-machine"
            ),
            "{prompt}"
        );
        assert!(!prompt.contains('\n'));
        assert_eq!(ttl_text(0), "Never");
    }

    fn host(id: &str, name: &str, via: &str, online: bool) -> SpaceHost {
        SpaceHost {
            id: id.into(),
            name: name.into(),
            via: via.into(),
            online,
            os: "macos".into(),
            limits: vec![],
            load: None,
        }
    }

    /// A Mac mini on the relay at its two macOS VMs, a Linux box over
    /// Tailscale and an offline studio.
    fn hosts() -> Vec<SpaceHost> {
        vec![
            SpaceHost {
                limits: vec![
                    HostLimit {
                        resource: "spaces".into(),
                        used: 2,
                        limit: 4,
                        reason: String::new(),
                    },
                    HostLimit {
                        resource: "macos_vms".into(),
                        used: 2,
                        limit: 2,
                        reason: "Apple's macOS license allows two macOS VMs per Mac".into(),
                    },
                ],
                ..host("m-mini", "Mac mini", "relay", true)
            },
            SpaceHost {
                os: "linux".into(),
                ..host("lab", "lab", "direct", true)
            },
            host("m-studio", "Studio", "relay", false),
        ]
    }

    fn menu(v: &WizardView) -> Vec<String> {
        v.placements
            .iter()
            .map(|o| {
                format!(
                    "{} [{}] {}{}{}",
                    o.id,
                    o.group,
                    o.label,
                    if o.enabled { "" } else { " (disabled)" },
                    if o.selected { " *" } else { "" }
                )
            })
            .collect()
    }

    /// macOS is never a dead end. With the built-in Lume (set up on the
    /// first create) This Mac just runs it. Set to use only this Mac's own
    /// Lume and without one, the error says so, offers the built-in one in
    /// one click, and one line says how another Mac joins.
    #[test]
    fn macos_runs_on_the_builtin_lume_or_says_how_to_get_one() {
        // The app counts a Lume cua sets up itself as ready.
        let builtin = WizardEnv {
            local_backends: Some(vec!["lume".into()]),
            lume_source: Some("auto".into()),
            ..env()
        };
        let s = reduce(
            &initial(&builtin),
            &WizardAction::ChooseOs { os: SpaceOs::Macos },
            &builtin,
        );
        let v = view(&s, &builtin);
        assert_eq!(v.placement_id, "local");
        assert!(
            v.placement_error.is_none() && v.runtime_switch.is_none() && v.placement_hint.is_none()
        );
        assert!(v.can_continue);

        let system = WizardEnv {
            local_available: false,
            local_reason: Some("No local runtime found (Docker or Lume).".into()),
            local_backends: Some(vec![]),
            lume_source: Some("system".into()),
            ..env()
        };
        let v = view(&s, &system);
        assert_eq!(
            v.placement_error.as_deref(),
            Some("This Mac\u{2019}s own Lume isn\u{2019}t installed.")
        );
        let switch = v.runtime_switch.expect("built-in offered");
        assert_eq!(
            (
                switch.setting.as_str(),
                switch.value.as_str(),
                switch.label.as_str()
            ),
            ("runtime.lume", "builtin", "Use built-in Lume")
        );
        assert_eq!(v.placement_hint.as_deref(), Some(OTHER_MAC_HINT));
        // Plain words that match today's app: no Machines page, no "Set up for access" switch to find.
        for hint in [OTHER_MAC_HINT, OTHER_COMPUTER_HINT] {
            assert!(
                hint.contains("install Cua Spaces on it and sign in"),
                "{hint}"
            );
            for gone in ["machines", "Set up for access"] {
                assert!(!hint.contains(gone), "{hint}");
            }
        }
        // Off a Mac, the other machine is any computer.
        for os in [SpaceOs::Windows, SpaceOs::Linux] {
            assert_eq!(
                view_on(&s, &system, os).placement_hint.as_deref(),
                Some(OTHER_COMPUTER_HINT)
            );
        }
        assert!(!v.can_continue);
        // Not on an Intel Mac (Lume needs Apple silicon).
        let intel = WizardEnv {
            host_arch: Some("amd64".into()),
            ..system.clone()
        };
        assert!(view(&s, &intel).runtime_switch.is_none());
    }

    /// A Linux Space with no Docker: the built-in Linux runtime counts as
    /// ready (set up on the first create). Set to use only this Mac's own
    /// engine and with none running, the error says so and offers the
    /// built-in runtime in one click.
    #[test]
    fn linux_runs_on_the_builtin_runtime_or_offers_it() {
        let builtin = WizardEnv {
            local_backends: Some(vec!["managed".into()]),
            linux_source: Some("auto".into()),
            ..env()
        };
        let s = reduce(
            &initial(&builtin),
            &WizardAction::ChooseOs { os: SpaceOs::Linux },
            &builtin,
        );
        let v = view(&s, &builtin);
        assert_eq!(v.placement_id, "local");
        assert!(v.placement_error.is_none() && v.runtime_switch.is_none());
        assert!(v.can_continue);

        let system = WizardEnv {
            local_available: false,
            local_reason: Some("No local runtime found (Docker or Lume).".into()),
            local_backends: Some(vec![]),
            linux_source: Some("system".into()),
            ..env()
        };
        let v = view(&s, &system);
        assert_eq!(
            v.placement_error.as_deref(),
            Some("No container engine is running on this Mac.")
        );
        let switch = v.runtime_switch.expect("built-in offered");
        assert_eq!(
            (
                switch.setting.as_str(),
                switch.value.as_str(),
                switch.label.as_str()
            ),
            ("runtime.linux", "builtin", "Use built-in runtime")
        );
        assert!(!v.can_continue);
        // Automatic needs no switch: cua sets the built-in one up itself.
        let auto = WizardEnv {
            linux_source: Some("auto".into()),
            ..system.clone()
        };
        assert!(view(&s, &auto).runtime_switch.is_none());
    }

    /// With your other Mac online and This Mac unable to run the image,
    /// New Space starts on that Mac, by name; a choice the person made
    /// stays.
    #[test]
    fn a_mac_that_cannot_run_it_starts_on_your_other_mac() {
        let e = WizardEnv {
            local_available: false,
            local_backends: Some(vec![]),
            hosts: vec![host("m-studio", "Studio", "relay", true)],
            ..env()
        };
        let s = reduce(
            &initial(&e),
            &WizardAction::ChooseOs { os: SpaceOs::Macos },
            &e,
        );
        let v = view(&s, &e);
        assert_eq!(v.placement_id, "host:m-studio");
        assert_eq!(v.host.as_deref(), Some("m-studio"));
        assert!(
            v.placement_error.is_none() && v.placement_hint.is_none() && v.runtime_switch.is_none()
        );
        assert!(v.can_continue);
        // Picked This Mac on purpose: it stays (with the install offered).
        let picked = reduce(
            &s,
            &WizardAction::ChoosePlacement { on: "local".into() },
            &e,
        );
        let picked = reduce(&picked, &WizardAction::ChooseOs { os: SpaceOs::Macos }, &e);
        let v = view(&picked, &e);
        assert_eq!(v.placement_id, "local");
        assert!(v.placement_error.is_some());
        assert!(v.placement_hint.is_none(), "your Mac is in the menu");
        // An offline Mac is listed but never chosen for you.
        let offline = WizardEnv {
            hosts: vec![host("m-studio", "Studio", "relay", false)],
            ..e
        };
        let s = reduce(
            &initial(&offline),
            &WizardAction::ChooseOs { os: SpaceOs::Macos },
            &offline,
        );
        let v = view(&s, &offline);
        assert_eq!(v.placement_id, "local");
        // One line says how it comes back.
        assert_eq!(
            v.placement_hint.as_deref(),
            Some(
                "Studio is offline. Open Cua Spaces on Studio; once it is back, choose it in Run on."
            )
        );
    }

    /// The "Run on" menu lists This Mac, your machines and your clouds.
    /// Disabled machines say why.
    #[test]
    fn the_run_on_menu_lists_every_machine_and_cloud() {
        let e = WizardEnv {
            hosts: hosts(),
            clouds: vec![aws()],
            ..env()
        };
        let s = initial(&e);
        let v = view(&s, &e);
        assert_eq!(
            menu(&v),
            [
                "auto [auto] Auto",
                "local [this-mac] This Mac *",
                "host:m-mini [hosts] Mac mini",
                "host:lab [hosts] lab",
                "host:m-studio [hosts] Studio (offline) (disabled)",
                "aws [clouds] AWS \u{b7} us-west-2",
            ]
        );
        let studio = &v.placements[4];
        assert_eq!(studio.detail, "Studio is offline.");
        assert_eq!(v.placements[0].detail, AUTO_PLACEMENT_DETAIL);
        assert_eq!(v.placements[2].detail, "Through the Cua relay");
        assert_eq!(v.placements[3].detail, "Over Tailscale or your network");
        // An offline machine cannot be chosen.
        let s1 = reduce(
            &s,
            &WizardAction::ChoosePlacement {
                on: "host:m-studio".into(),
            },
            &e,
        );
        assert_eq!(s1.placement, Location::Local);
        // The connected cloud can.
        let on_aws = reduce(&s, &WizardAction::ChoosePlacement { on: "aws".into() }, &e);
        assert_eq!(view(&on_aws, &e).placement_id, "aws");
    }

    /// Auto ("the least-loaded of your machines") is offered only while you
    /// have a machine that provides Spaces, never chosen for you, and
    /// creates with `on="auto"`: the machine's own engine, no price, no
    /// guessed architecture.
    #[test]
    fn auto_places_on_the_least_loaded_machine_only_with_machines() {
        // No machine of yours: no Auto, and it cannot be chosen.
        let alone = env();
        let s = initial(&alone);
        assert!(
            view(&s, &alone).placements.iter().all(|o| o.id != "auto"),
            "no Auto without a machine that provides Spaces"
        );
        let s1 = reduce(
            &s,
            &WizardAction::ChoosePlacement { on: "auto".into() },
            &alone,
        );
        assert_eq!(s1.placement, Location::Local);
        let s1 = reduce(
            &s,
            &WizardAction::SetPlacement {
                placement: Location::Auto,
            },
            &alone,
        );
        assert_eq!(s1.placement, Location::Local);

        // With machines: offered first, This Mac stays the default (even
        // when the setting says Auto).
        let e = WizardEnv {
            hosts: hosts(),
            local_backends: Some(vec!["docker".into(), "lume".into()]),
            ..env()
        };
        for e in [
            e.clone(),
            WizardEnv {
                default_location: Location::Auto,
                ..e.clone()
            },
        ] {
            let v = view(&initial(&e), &e);
            assert_eq!(v.placement_id, "local");
            assert_eq!(create_args(&v.plan).on, "local");
            let auto = &v.placements[0];
            assert_eq!(
                (
                    auto.id.as_str(),
                    auto.label.as_str(),
                    auto.enabled,
                    auto.selected
                ),
                ("auto", "Auto", true, false)
            );
        }

        // Chosen: on="auto", the machine picks its engine.
        let s = reduce(
            &initial(&e),
            &WizardAction::ChoosePlacement { on: "auto".into() },
            &e,
        );
        assert_eq!(s.placement, Location::Auto);
        let v = view(&s, &e);
        assert_eq!(v.placement_id, "auto");
        assert!(v.can_continue, "{:?}", v.placement_error);
        assert_eq!(v.runtimes.len(), 1);
        assert_eq!(v.price, None);
        assert_eq!(v.gpu, None);
        let args = create_args(&v.plan);
        assert_eq!(args.on, "auto");
        assert_eq!(args.disk_gb, None);
        // The machines went away: back on this Mac.
        let gone = WizardEnv {
            hosts: vec![],
            ..e.clone()
        };
        assert_eq!(create_args(&view(&s, &gone).plan).on, "local");
    }

    fn microvm_tile(v: &WizardView) -> &Tile {
        v.kind_tiles.iter().find(|t| t.id == "microvm").unwrap()
    }

    /// A Mac whose runtime doctor reports `ready`, with `details` for the
    /// rows that are not.
    fn mac_env(ready: &[&str], details: &[(&str, &str)]) -> WizardEnv {
        WizardEnv {
            local_backends: Some(ready.iter().map(|b| b.to_string()).collect()),
            local_details: Some(
                details
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            ),
            ..env()
        }
    }

    /// MicroVM is a third kind: offered where this machine's doctor reports
    /// a microVM runtime ready, and it creates `kind="microvm"` from the
    /// container image (what `cua sandbox create --kind microvm` sends).
    #[test]
    fn microvm_is_offered_where_this_machine_runs_one() {
        let e = mac_env(&["docker", "lume", "containerization"], &[]);
        let s = initial(&e);
        let v = view(&s, &e);
        assert_eq!(
            v.kind_tiles
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            ["container", "vm", "microvm"]
        );
        let t = microvm_tile(&v);
        assert_eq!(
            (t.title.as_str(), t.enabled, t.pressed),
            ("MicroVM", true, false)
        );

        let s = reduce(
            &s,
            &WizardAction::ChooseKind {
                kind: SpaceKind::Microvm,
            },
            &e,
        );
        let v = view(&s, &e);
        assert!(microvm_tile(&v).pressed);
        assert!(!v.kind_tiles[0].pressed);
        assert_eq!(
            v.image.variant,
            SpaceKind::Container,
            "it boots the container image"
        );
        let args = create_args(&v.plan);
        assert_eq!(args.kind, SpaceKind::Microvm);
        assert_eq!(args.runtime, Runtime::Auto);
        assert_eq!(args.on, "local");
        assert_eq!(
            serde_json::to_value(&args).unwrap()["kind"],
            serde_json::json!("microvm")
        );
        // The runtime menu: Automatic and the microVM runtimes ready here.
        assert_eq!(
            v.runtimes
                .iter()
                .map(|r| r.value.as_str())
                .collect::<Vec<_>>(),
            ["auto", "containerization"]
        );
        assert!(v.runtime_enabled);
        let fact = |label: &str| {
            v.summary
                .iter()
                .find(|f| f.label == label)
                .map(|f| f.value.clone())
        };
        assert_eq!(fact("Kind").as_deref(), Some("MicroVM"));
        assert_eq!(
            fact("Runtime").as_deref(),
            Some("Apple Containerization microVM on this Mac")
        );
        assert!(v.can_continue);

        // Back to a container: a plain container again.
        let s = reduce(
            &s,
            &WizardAction::ChooseKind {
                kind: SpaceKind::Container,
            },
            &e,
        );
        let v = view(&s, &e);
        assert_eq!(create_args(&v.plan).kind, SpaceKind::Container);
        assert!(!microvm_tile(&v).pressed);
    }

    /// cua's own monitor comes before Apple's Containerization (the order
    /// `auto` picks them), and a runtime picked in the menu is sent.
    #[test]
    fn microvm_runtime_follows_the_doctor_and_the_menu() {
        let e = mac_env(&["docker", "vz", "containerization"], &[]);
        let s = reduce(
            &initial(&e),
            &WizardAction::ChooseKind {
                kind: SpaceKind::Microvm,
            },
            &e,
        );
        let v = view(&s, &e);
        assert_eq!(
            v.runtimes
                .iter()
                .map(|r| r.value.as_str())
                .collect::<Vec<_>>(),
            ["auto", "vz", "containerization"]
        );
        // Settings, Advanced, Runtimes says which runtimes run them.
        assert_eq!(
            local_microvm_status(&e, SpaceOs::Macos),
            MicrovmStatus::Ready(vec![Runtime::Vz, Runtime::Containerization])
        );
        let s = reduce(
            &s,
            &WizardAction::SetRuntime {
                runtime: Runtime::Containerization,
            },
            &e,
        );
        let v = view(&s, &e);
        assert_eq!(create_args(&v.plan).runtime, Runtime::Containerization);
        // On Linux with KVM: Firecracker.
        let linux = WizardEnv {
            host_arch: Some("amd64".into()),
            ..mac_env(&["docker", "firecracker"], &[])
        };
        let s = reduce(
            &initial(&linux),
            &WizardAction::ChooseKind {
                kind: SpaceKind::Microvm,
            },
            &linux,
        );
        let v = view_on(&s, &linux, SpaceOs::Linux);
        assert_eq!(
            local_microvm_status(&linux, SpaceOs::Linux),
            MicrovmStatus::Ready(vec![Runtime::Firecracker])
        );
        assert_eq!(create_args(&v.plan).kind, SpaceKind::Microvm);
    }

    /// Where no microVM runtime is ready, MicroVM is greyed out with no
    /// words in New Space (Settings, Advanced, Runtimes says why), and
    /// choosing it does nothing.
    #[test]
    fn microvm_is_greyed_out_and_settings_says_why() {
        let cases: [(WizardEnv, SpaceOs, &str); 8] = [
            // A Mac before macOS 26 without cua's monitor.
            (
                mac_env(
                    &["docker", "lume"],
                    &[(
                        "containerization",
                        "Apple's Containerization runs on Apple silicon Macs (macOS 26 or later)",
                    )],
                ),
                SpaceOs::Macos,
                "Needs macOS 26.",
            ),
            (
                WizardEnv {
                    host_arch: Some("amd64".into()),
                    ..mac_env(&["docker"], &[])
                },
                SpaceOs::Macos,
                "Needs a Mac with Apple silicon.",
            ),
            (
                mac_env(
                    &["docker"],
                    &[(
                        "firecracker",
                        "microVMs need /dev/kvm (read-write) on this Linux host",
                    )],
                ),
                SpaceOs::Linux,
                "Needs Linux with KVM.",
            ),
            (
                // Firecracker installs on the first create; passt is the host's.
                mac_env(
                    &["docker"],
                    &[(
                        "firecracker",
                        "microVM Spaces need passt for their network. Install it (Ubuntu and Debian: sudo apt-get install passt; Fedora: sudo dnf install passt), then create the Space again; missing: pasta (passt)",
                    )],
                ),
                SpaceOs::Linux,
                "Needs passt: sudo apt-get install passt.",
            ),
            (
                mac_env(
                    &["docker"],
                    &[(
                        "firecracker",
                        "Firecracker microVMs are not set up; missing: mkfs.ext4 (e2fsprogs)",
                    )],
                ),
                SpaceOs::Linux,
                "Needs the microVM tools: see cua runtime doctor.",
            ),
            (
                mac_env(&["docker"], &[]),
                SpaceOs::Windows,
                "Needs the Windows Hypervisor Platform: see cua runtime doctor.",
            ),
            (
                mac_env(
                    &["docker"],
                    &[(
                        "firecracker",
                        "microVMs need the Windows feature Windows Hypervisor Platform",
                    )],
                ),
                SpaceOs::Windows,
                "MicroVMs need the Windows feature Windows Hypervisor Platform.",
            ),
            (
                WizardEnv {
                    local_backends: None,
                    ..env()
                },
                SpaceOs::Macos,
                OFFER_NOT_CHECKED,
            ),
        ];
        for (e, os, why) in cases {
            let s = initial(&e);
            let v = view_on(&s, &e, os);
            let t = microvm_tile(&v);
            assert!(!t.enabled, "{why}");
            // New Space only greys it out; Settings, Advanced, Runtimes says why.
            assert_eq!(t.detail, "", "{why}");
            assert_eq!(
                local_microvm_status(&e, os),
                if why == OFFER_NOT_CHECKED {
                    MicrovmStatus::Checking
                } else {
                    MicrovmStatus::Blocked(why.to_string())
                },
            );
            let chosen = reduce(
                &s,
                &WizardAction::ChooseKind {
                    kind: SpaceKind::Microvm,
                },
                &e,
            );
            assert!(!chosen.microvm, "{why}");
            assert_eq!(
                create_args(&view_on(&chosen, &e, os).plan).kind,
                SpaceKind::Container
            );
        }
        // A macOS image is never a microVM.
        let e = mac_env(&["docker", "lume", "vz"], &[]);
        let s = reduce(
            &initial(&e),
            &WizardAction::ChooseOs { os: SpaceOs::Macos },
            &e,
        );
        let v = view(&s, &e);
        assert!(!microvm_tile(&v).enabled);
        assert_eq!(microvm_tile(&v).detail, "");
    }

    /// On one of your machines, MicroVM follows the kinds it reports.
    #[test]
    fn microvm_on_your_machine_follows_its_kinds() {
        let load = |kinds: &[&str]| HostLoad {
            kinds: kinds.iter().map(|k| k.to_string()).collect(),
            ..Default::default()
        };
        let linux = SpaceHost {
            os: "linux".into(),
            load: Some(load(&["container", "microvm"])),
            ..host("box", "Linux box", "relay", true)
        };
        let mini = SpaceHost {
            load: Some(load(&["container", "vm"])),
            ..host("mini", "Mac mini", "relay", true)
        };
        let e = WizardEnv {
            hosts: vec![linux, mini],
            ..mac_env(&["docker", "lume"], &[])
        };
        let on = |id: &str| {
            reduce(
                &initial(&e),
                &WizardAction::ChoosePlacement {
                    on: format!("host:{id}"),
                },
                &e,
            )
        };
        let s = reduce(
            &on("box"),
            &WizardAction::ChooseKind {
                kind: SpaceKind::Microvm,
            },
            &e,
        );
        let v = view(&s, &e);
        assert!(microvm_tile(&v).pressed);
        let args = create_args(&v.plan);
        assert_eq!(
            (args.on.as_str(), args.kind),
            ("host:box", SpaceKind::Microvm)
        );
        let v = view(&on("mini"), &e);
        assert!(!microvm_tile(&v).enabled);
        assert_eq!(microvm_tile(&v).detail, "");
        // Moving to a machine without microVMs makes it a container.
        let moved = reduce(
            &s,
            &WizardAction::ChoosePlacement {
                on: "host:mini".into(),
            },
            &e,
        );
        assert_eq!(
            create_args(&view(&moved, &e).plan).kind,
            SpaceKind::Container
        );
        // Auto: one of them runs microVMs.
        let auto = reduce(
            &initial(&e),
            &WizardAction::ChoosePlacement { on: "auto".into() },
            &e,
        );
        assert!(microvm_tile(&view(&auto, &e)).enabled);
    }

    /// A machine's sidebar line: what runs there and its CPU, "Paused"
    /// while it takes nothing, nothing while offline or unreported.
    #[test]
    fn a_machine_says_how_busy_it_is() {
        let load = HostLoad {
            millicpus_total: 10_000,
            millicpus_free: 6_000,
            memory_total_mb: 32_768,
            memory_free_mb: 16_384,
            spaces: 3,
            problem: String::new(),
            kinds: vec![],
        };
        let busy = SpaceHost {
            load: Some(load.clone()),
            ..host("m-mini", "Mac mini", "relay", true)
        };
        assert_eq!(
            host_load_text(&busy).as_deref(),
            Some("3 running \u{b7} 40% CPU")
        );
        let paused = SpaceHost {
            load: Some(HostLoad {
                problem: "sharing is paused".into(),
                ..load.clone()
            }),
            ..busy.clone()
        };
        assert_eq!(host_load_text(&paused).as_deref(), Some("Paused"));
        let no_cpu = SpaceHost {
            load: Some(HostLoad {
                millicpus_total: 0,
                millicpus_free: 0,
                spaces: 0,
                ..load
            }),
            ..busy.clone()
        };
        assert_eq!(host_load_text(&no_cpu).as_deref(), Some("0 running"));
        let offline = SpaceHost {
            online: false,
            ..busy
        };
        assert_eq!(host_load_text(&offline), None);
        assert_eq!(host_load_text(&host("lab", "lab", "direct", true)), None);
    }

    /// A machine the relay sees connected whose owner stopped sharing it is
    /// online (as the Machines page says) and listed as not sharing, with
    /// the line the SDK's create gives, not as offline. It is never chosen
    /// for you and blocks Continue when picked.
    #[test]
    fn a_machine_that_stopped_sharing_is_listed_as_not_sharing_not_offline() {
        let stopped = |reason: &str| SpaceHost {
            limits: vec![HostLimit {
                resource: HOST_SHARING_STOPPED.into(),
                used: 0,
                limit: 0,
                reason: reason.into(),
            }],
            ..host("m-gamma", "gamma-4 Mac Studio", "relay", true)
        };
        let e = WizardEnv {
            hosts: vec![stopped("")],
            ..env()
        };
        let line = "gamma-4 Mac Studio stopped sharing: ask its owner to Resume sharing \
                    (or run `cua host start` there).";
        let v = view(&initial(&e), &e);
        assert_eq!(
            menu(&v),
            [
                "auto [auto] Auto",
                "local [this-mac] This Mac *",
                "host:m-gamma [hosts] gamma-4 Mac Studio (not sharing) (disabled)",
            ]
        );
        assert_eq!(v.placements[2].detail, line);
        // The SDK's own words win, with one full stop.
        let sdk = WizardEnv {
            hosts: vec![stopped(
                "gamma-4 Mac Studio stopped sharing: ask its owner to Resume sharing (or run `cua host start` there)",
            )],
            ..env()
        };
        assert_eq!(view(&initial(&sdk), &sdk).placements[2].detail, line);
        // It is online: not "offline", and never chosen for you.
        let s = reduce(
            &initial(&e),
            &WizardAction::ChooseOs { os: SpaceOs::Macos },
            &e,
        );
        let v = view(&s, &e);
        assert_eq!(v.placement_id, "local");
        assert!(!v.placements[2].label.contains("offline"));
        // Said once, where an offline machine's hint would be.
        assert_eq!(v.placement_hint.as_deref(), Some(line));
        // Picked on purpose (a preset): Continue says why not.
        let picked = reduce(
            &s,
            &WizardAction::ChoosePlacement {
                on: "host:m-gamma".into(),
            },
            &e,
        );
        assert_eq!(picked.placement, Location::Local, "it cannot be chosen");
        // The same words when the machine is the one the wizard is on.
        let on = WizardState {
            placement: Location::Host,
            host: Some("m-gamma".into()),
            picked: true,
            ..initial(&e)
        };
        let v = view(&on, &e);
        assert!(!v.can_continue);
        assert_eq!(v.placement_error.as_deref(), Some(line));
        // Offline wins: it says nothing about sharing then.
        let gone = SpaceHost {
            online: false,
            ..stopped("")
        };
        assert_eq!(gone.stopped_sharing(), None);
        let e = WizardEnv {
            hosts: vec![gone],
            ..env()
        };
        assert_eq!(
            view(&initial(&e), &e).placements[2].label,
            "gamma-4 Mac Studio (offline)"
        );
    }

    /// Choosing a machine creates there (`host:<id>`) with its own engine,
    /// no price and no guessed architecture; a machine at its limit for
    /// macOS says so and blocks Continue.
    #[test]
    fn a_machine_of_yours_hosts_the_space() {
        let e = WizardEnv {
            hosts: hosts(),
            local_backends: Some(vec!["docker".into(), "lume".into()]),
            ..env()
        };
        let s = reduce(
            &initial(&e),
            &WizardAction::ChoosePlacement {
                on: "host:lab".into(),
            },
            &e,
        );
        assert_eq!(
            (s.placement, s.host.as_deref()),
            (Location::Host, Some("lab"))
        );
        let v = view(&s, &e);
        assert!(v.can_continue, "{:?}", v.placement_error);
        assert_eq!(v.placement_id, "host:lab");
        assert_eq!(v.runtimes.len(), 1, "the machine picks its engine");
        let s3 = reduce(
            &reduce(&s, &WizardAction::Next, &e),
            &WizardAction::Next,
            &e,
        );
        let s3 = reduce(&s3, &WizardAction::Next, &e);
        let v = view(&s3, &e);
        let fact = |l: &str| {
            v.summary
                .iter()
                .find(|f| f.label == l)
                .map(|f| f.value.clone())
        };
        assert_eq!(fact("Runs on").as_deref(), Some("lab"));
        assert_eq!(fact("Runtime").as_deref(), Some("Container on lab"));
        assert_eq!(fact("Architecture"), None);
        assert_eq!(fact("Cost"), None);
        assert_eq!(v.price, None);
        assert_eq!(v.gpu, None);
        let args = create_args(&v.plan);
        assert_eq!(args.on, "host:lab");
        assert_eq!((args.cpus, args.memory_mb), (Some(2), Some(4096)));
        // macOS: the Linux box is not a Mac, the Mac mini is at its limit.
        let mac = reduce(&s, &WizardAction::ChooseOs { os: SpaceOs::Macos }, &e);
        let v = view(&mac, &e);
        assert!(!v.can_continue);
        assert_eq!(
            v.placement_error.as_deref(),
            Some("lab cannot run macOS: it is not a Mac.")
        );
        let labels: Vec<&str> = v.placements.iter().map(|o| o.label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "Auto",
                "This Mac",
                "Mac mini (at its limit)",
                "lab (not a Mac)",
                "Studio (offline)"
            ]
        );
        assert_eq!(
            v.placements[2].detail,
            "Mac mini is at its limit: Apple's macOS license allows two macOS VMs per Mac."
        );
        // Linux on the Mac mini is fine (two of four Spaces in use).
        let mini = reduce(
            &initial(&e),
            &WizardAction::ChoosePlacement {
                on: "host:m-mini".into(),
            },
            &e,
        );
        assert!(view(&mini, &e).can_continue);
        // The machine leaves the list: this Mac again.
        let gone = WizardEnv {
            hosts: vec![],
            ..e.clone()
        };
        assert_eq!(view(&mini, &gone).placement_id, "local");
    }

    #[test]
    fn address_shapes() {
        assert!(looks_like_address("10.0.0.5:3211"));
        assert!(looks_like_address("https://host.example/"));
        assert!(looks_like_address("[::1]:3211"));
        assert!(!looks_like_address("host name"));
        assert!(!looks_like_address(""));
        assert!(!looks_like_address("host:abc"));
        assert!(
            friendly_add_error("status: Unauthenticated")
                .starts_with("This Space didn\u{2019}t accept")
        );
    }

    fn act(s: &WizardState, a: WizardAction) -> WizardState {
        reduce(s, &a, &env())
    }

    fn rows(v: &WizardView) -> Vec<String> {
        v.image_field
            .groups
            .iter()
            .flat_map(|g| g.rows.iter().map(|r| r.image_ref.clone()))
            .collect()
    }

    #[test]
    fn image_refs_validate() {
        for ok in [
            "ghcr.io/trycua/linux:24.04",
            "ghcr.io/org/app:tag",
            "ubuntu",
            "library/ubuntu:22.04",
            "localhost:5000/team/app",
            "registry.example.com:443/a/b-c__d.e:v1.2-rc_3",
            "ghcr.io/org/app@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "  ghcr.io/org/app:tag  ",
        ] {
            assert_eq!(validate_image_ref(ok), None, "{ok}");
        }
        let err = |r: &str| validate_image_ref(r).unwrap();
        assert_eq!(err(""), "Enter an image, like ghcr.io/org/app:tag.");
        assert_eq!(
            err("ghcr.io/org/app:tag x"),
            "An image reference has no spaces."
        );
        assert_eq!(
            err("ghcr.io/Org/App:1"),
            "Use lowercase letters in the image name."
        );
        // Any catalog entry that is not published yet (none once all are).
        if let Some(unpublished) = catalog().all.iter().find(|i| !i.published) {
            assert_eq!(
                err(&unpublished.image_ref),
                "This image is not published yet."
            );
        }
        for bad in [
            "ghcr.io/org/app:",
            "ghcr.io//app",
            "ghcr.io/org/app:-tag",
            "ghcr.io/org/-app",
            "ghcr.io/org/app@sha256:xyz",
            "a..b/c",
            ":tag",
            "/app",
        ] {
            assert_eq!(
                err(bad),
                "Not an image reference, like ghcr.io/org/app:tag.",
                "{bad}"
            );
        }
    }

    #[test]
    fn suggestions_filter_by_every_word() {
        let all: usize = image_suggestions("").iter().map(|g| g.images.len()).sum();
        assert_eq!(all, picker_images().len());
        let refs = |q: &str| -> Vec<String> {
            image_suggestions(q)
                .into_iter()
                .flat_map(|g| g.images.into_iter().map(|i| i.image_ref))
                .collect()
        };
        // Derived from the catalog, so publishing an image changes nothing
        // here: a query keeps exactly the published images whose ref or
        // name has every word (any case).
        let expect = |q: &str| -> Vec<String> {
            let words: Vec<String> = q.split_whitespace().map(str::to_lowercase).collect();
            catalog()
                .groups
                .iter()
                .flat_map(|g| g.images.iter())
                .filter(|i| {
                    let hay = format!("{} {}", i.image_ref, i.name).to_lowercase();
                    words.iter().all(|w| hay.contains(w.as_str()))
                })
                .map(|i| i.image_ref.clone())
                .collect()
        };
        assert!(!refs("WINDOWS").is_empty());
        assert_eq!(refs("WINDOWS"), expect("windows"));
        assert!(
            refs("ubuntu vm")
                .iter()
                .all(|r| refs("ubuntu").contains(r) && refs("vm").contains(r))
        );
        assert_eq!(
            refs("ubuntu vm"),
            refs("ubuntu")
                .into_iter()
                .filter(|r| refs("vm").contains(r))
                .collect::<Vec<_>>(),
            "every word must match, the name counts"
        );
        assert!(!refs("ubuntu vm").is_empty());
        assert!(refs("macos").iter().all(|r| r.contains("macos")));
        assert!(refs("no-such-image").is_empty());
        // Only published catalog entries are ever suggested (tiers join once CI publishes them).
        let catalog: serde_json::Value =
            serde_json::from_str(include_str!("../../../../images/sandbox-images.json")).unwrap();
        let published: std::collections::HashSet<String> = catalog["images"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["published"].as_bool() == Some(true) || i["local_build"].is_string())
            .filter_map(|i| i["ref"].as_str().map(str::to_string))
            .collect();
        for r in refs("slim").iter().chain(refs("").iter()) {
            assert!(published.contains(r), "unpublished image suggested: {r}");
        }
    }

    fn pressed_os(v: &WizardView) -> Vec<String> {
        v.os_tiles
            .iter()
            .filter(|t| t.pressed)
            .map(|t| t.id.clone())
            .collect()
    }

    #[test]
    fn benchmark_images_stay_out_of_the_pickers() {
        assert!(picker_images().iter().all(|i| i.group != "benchmark"));
        assert!(picker_groups().iter().all(|g| g.id != "benchmark"));
    }

    #[test]
    fn image_field_keyboard_and_custom_refs() {
        let s = initial(&env());
        let v = view(&s, &env());
        assert!(!v.image_field.open);
        assert_eq!(v.image_field.text, "ghcr.io/trycua/linux:24.04");
        // Opening shows the selected OS's presets (Linux), the current one
        // highlighted, and an echo of the same text does not start filtering.
        let s = act(&s, WizardAction::OpenImageSuggestions);
        let s = act(
            &s,
            WizardAction::SetImageText {
                text: "ghcr.io/trycua/linux:24.04".into(),
            },
        );
        let v = view(&s, &env());
        assert!(v.image_field.open);
        let linux: Vec<String> = picker_images()
            .into_iter()
            .filter(|i| i.os == SpaceOs::Linux)
            .map(|i| i.image_ref)
            .collect();
        assert_eq!(rows(&v), linux);
        assert!(
            v.image_field.groups[0].rows[0].highlighted && v.image_field.groups[0].rows[0].selected
        );
        assert_eq!(pressed_os(&v), ["linux"]);
        // Down twice, up once, Return: the second preset.
        let mut s = s;
        for d in [1, 1, -1] {
            s = act(&s, WizardAction::MoveImageSuggestion { delta: d });
        }
        s = act(&s, WizardAction::PickImageSuggestion);
        let v = view(&s, &env());
        assert!(!v.image_field.open);
        assert_eq!(v.image.image_ref, "ghcr.io/trycua/linux:24.04-disk");
        assert_eq!(
            v.image_field.text, v.image.image_ref,
            "picking fills the field"
        );
        // Typing is custom: no OS is chosen, every OS's presets filter by
        // the text, nothing is highlighted; Down highlights the first match.
        s = act(&s, WizardAction::SetImageText { text: "win".into() });
        let v = view(&s, &env());
        assert_eq!(
            rows(&v),
            [
                "ghcr.io/trycua/windows:2022",
                "ghcr.io/trycua/windows:11",
                "ghcr.io/trycua/windows:2025",
                "ghcr.io/trycua/windows:2019",
                "ghcr.io/trycua/windows:10"
            ]
        );
        assert!(pressed_os(&v).is_empty(), "typing unselects the OS");
        assert!(!v.image_field.groups[0].rows[0].highlighted);
        s = act(&s, WizardAction::MoveImageSuggestion { delta: 1 });
        s = act(&s, WizardAction::PickImageSuggestion);
        let v = view(&s, &env());
        assert_eq!(v.image.image_ref, "ghcr.io/trycua/windows:2022");
        assert_eq!(pressed_os(&v), ["windows"], "a preset selects its OS again");
        // Opening now lists only Windows presets.
        let open = act(&s, WizardAction::OpenImageSuggestions);
        assert!(
            rows(&view(&open, &env()))
                .iter()
                .all(|r| r.contains("/windows:"))
        );
        // A malformed ref blocks Continue with one line.
        s = act(
            &s,
            WizardAction::SetImageText {
                text: "ghcr.io/Acme/x".into(),
            },
        );
        let v = view(&s, &env());
        assert!(!v.can_continue);
        assert_eq!(
            v.fields[1].error.as_deref(),
            Some("Use lowercase letters in the image name.")
        );
        // Escape closes.
        s = act(&s, WizardAction::DismissImageSuggestions);
        assert!(!view(&s, &env()).image_field.open);
        // Back to Linux, then a custom ref: used as typed, run like the preset.
        s = act(&s, WizardAction::ChooseOs { os: SpaceOs::Linux });
        s = act(
            &s,
            WizardAction::SetImageText {
                text: "ghcr.io/acme/desktop:1.2".into(),
            },
        );
        s = act(&s, WizardAction::PickImageSuggestion);
        let v = view(&s, &env());
        assert!(v.image_field.custom && v.image_field.error.is_none() && v.can_continue);
        assert_eq!(v.image.image_ref, "ghcr.io/acme/desktop:1.2");
        assert!(pressed_os(&v).is_empty());
        // Opening with a custom ref shows every OS's presets.
        let open = act(&s, WizardAction::OpenImageSuggestions);
        assert_eq!(rows(&view(&open, &env())).len(), picker_images().len());
        assert_eq!(v.image.variant, SpaceKind::Container);
        // Kind keeps the typed ref and switches the engine.
        s = act(
            &s,
            WizardAction::ChooseKind {
                kind: SpaceKind::Vm,
            },
        );
        let v = view(&s, &env());
        assert_eq!(v.image.image_ref, "ghcr.io/acme/desktop:1.2");
        assert_eq!(v.image.local, Some(LocalEngine::Qemu));
        let args = create_args(&v.plan);
        assert_eq!(args.image, "ghcr.io/acme/desktop:1.2");
        assert_eq!(args.kind, SpaceKind::Vm);
        // Typing a preset's ref exactly selects it.
        s = act(
            &s,
            WizardAction::SetImageText {
                text: "ghcr.io/trycua/macos:26".into(),
            },
        );
        let v = view(&s, &env());
        assert!(!v.image_field.custom);
        assert_eq!(v.image.os, SpaceOs::Macos);
    }

    #[test]
    fn fields_per_step_and_address_submit() {
        let e = env();
        let s = initial(&e);
        let ids = |s: &WizardState| -> Vec<String> {
            view(s, &e).fields.into_iter().map(|f| f.id).collect()
        };
        assert_eq!(
            ids(&s),
            [
                "os",
                "image",
                "placement",
                "kind",
                "runtime",
                "connect-cloud"
            ]
        );
        let s1 = reduce(&s, &WizardAction::Next, &e);
        assert_eq!(
            ids(&s1),
            ["cpus", "memory"],
            "a container's disk is its engine's"
        );
        let s2 = reduce(&s1, &WizardAction::Next, &e);
        assert_eq!(ids(&s2), ["name", "open-when-ready"]);
        let mut a = reduce(&s, &WizardAction::ShowAddress, &e);
        assert_eq!(ids(&a), ["address", "token", "address-name"]);
        for act in [
            WizardAction::SetAddress {
                url: " 10.0.0.5:3211 ".into(),
            },
            WizardAction::SetToken { token: "  ".into() },
            WizardAction::SetAddressName {
                name: " lab ".into(),
            },
        ] {
            a = reduce(&a, &act, &e);
        }
        assert_eq!(
            view(&a, &e).address.submit,
            Some(AddressSubmit {
                url: "10.0.0.5:3211".into(),
                token: None,
                name: Some("lab".into())
            })
        );
    }

    /// Clicking a slider's number lets its value be typed: a value within
    /// the slider's limits is used; one outside keeps the field open with
    /// why, and Continue waits for it.
    #[test]
    fn a_resource_value_can_be_typed_within_the_sliders_limits() {
        let e = env();
        let s = reduce(&initial(&e), &WizardAction::Next, &e);
        assert_eq!(s.step, 1);
        let edit = |s: &WizardState, field, text: &str| {
            let s = reduce(s, &WizardAction::EditResource { field }, &e);
            reduce(&s, &WizardAction::SetResourceText { text: text.into() }, &e)
        };
        let field_error = |v: &WizardView, id: &str| {
            v.fields
                .iter()
                .find(|f| f.id == id)
                .and_then(|f| f.error.clone())
        };
        // Clicking shows the value as it is.
        let open = reduce(
            &s,
            &WizardAction::EditResource {
                field: ResourceField::Cpus,
            },
            &e,
        );
        assert_eq!(
            view(&open, &e).resource_edit.map(|r| r.text),
            Some(view(&s, &e).cpus.to_string())
        );
        // Within the limits (a unit is fine): used, and the field closes.
        let typed = reduce(
            &edit(&s, ResourceField::Cpus, " 6 cores"),
            &WizardAction::CommitResource,
            &e,
        );
        let v = view(&typed, &e);
        assert_eq!((v.cpus, v.cpus_text.as_str()), (6, "6 cores"));
        assert!(v.resource_edit.is_none());
        let typed = reduce(
            &edit(&s, ResourceField::Memory, "12 GB"),
            &WizardAction::CommitResource,
            &e,
        );
        assert_eq!(view(&typed, &e).memory_text, "12 GB");
        // Outside: the slider's limits, said on the field; nothing changes
        // and Continue waits.
        let (lo, hi) = MEMORY_GB_RANGE;
        for (field, text, why) in [
            (ResourceField::Cpus, "9", "Choose 1 to 8 cores.".to_string()),
            (ResourceField::Cpus, "0", "Choose 1 to 8 cores.".to_string()),
            (
                ResourceField::Memory,
                "64",
                format!("Choose {lo} to {hi} GB."),
            ),
            (
                ResourceField::Memory,
                "lots",
                "Enter a whole number.".to_string(),
            ),
            (
                ResourceField::Memory,
                "",
                "Enter a whole number.".to_string(),
            ),
        ] {
            let bad = reduce(&edit(&s, field, text), &WizardAction::CommitResource, &e);
            let v = view(&bad, &e);
            assert_eq!(
                v.resource_edit.as_ref().and_then(|r| r.error.as_deref()),
                Some(why.as_str()),
                "{text}"
            );
            assert_eq!(field_error(&v, field.id()), Some(why.clone()));
            assert!(!v.can_continue, "{text}");
            assert_eq!(
                (v.cpus, v.memory_gb),
                (view(&s, &e).cpus, view(&s, &e).memory_gb)
            );
            assert_eq!(reduce(&bad, &WizardAction::Next, &e).step, 1, "{text}");
            // Escape keeps the slider's value and clears the error.
            let v = view(&reduce(&bad, &WizardAction::CancelResource, &e), &e);
            assert!(
                v.resource_edit.is_none()
                    && v.can_continue
                    && field_error(&v, field.id()).is_none()
            );
        }
        // Continue uses a valid typed value.
        let next = reduce(&edit(&s, ResourceField::Cpus, "3"), &WizardAction::Next, &e);
        assert_eq!(
            (next.step, next.cpus, next.resource_edit.clone()),
            (2, 3, None)
        );
    }

    /// The disk takes a typed size between the image's and the room on its
    /// volume, with the slider's words when it is outside.
    #[test]
    fn a_typed_disk_size_keeps_the_images_disk_and_the_volumes_room() {
        let e = WizardEnv {
            storage: Some(LocalStorage {
                reserve_bytes: 5 * GIB,
                lume: Some(vol(212, "Macintosh HD")),
                qemu: Some(StorageVolume {
                    total_bytes: 300 * GIB,
                    ..vol(212, "Macintosh HD")
                }),
                container: Some(vol(40, "Colima")),
                pulled: vec![],
                linux_runtime_download_bytes: 0,
            }),
            ..storage_env()
        };
        let s = on("ghcr.io/trycua/linux:24.04-disk", &e);
        let min = view(&s, &e).min_disk_gb;
        assert_eq!(view(&s, &e).max_disk_gb, 300);
        let typed = |text: &str| {
            let t = reduce(
                &s,
                &WizardAction::EditResource {
                    field: ResourceField::Disk,
                },
                &e,
            );
            let t = reduce(&t, &WizardAction::SetResourceText { text: text.into() }, &e);
            reduce(&t, &WizardAction::CommitResource, &e)
        };
        let v = view(&typed("120"), &e);
        assert_eq!((v.disk_gb, v.plan.disk_gb), (120, Some(120)));
        let small = view(&typed(&(min - 1).to_string()), &e);
        assert_eq!(
            small.resource_edit.and_then(|r| r.error),
            Some(format!(
                "A VM disk cannot shrink below the image's {min} GB."
            ))
        );
        let big = view(&typed("301"), &e);
        assert_eq!(
            big.resource_edit.and_then(|r| r.error).as_deref(),
            Some("Macintosh HD has room for up to 300 GB.")
        );
        // A container has no disk slider: nothing to type.
        let c = on("ghcr.io/trycua/linux:24.04", &e);
        let c = reduce(
            &c,
            &WizardAction::EditResource {
                field: ResourceField::Disk,
            },
            &e,
        );
        assert!(c.resource_edit.is_none());
    }

    /// Left empty, the Space gets the name generated when the wizard
    /// opened: the Name field's placeholder, the Summary and the create all
    /// say it. A typed name wins.
    #[test]
    fn an_unnamed_space_shows_and_gets_its_generated_name() {
        let e = env();
        let s = initial(&e);
        assert_eq!(s.generated_name, generated_space_name(Some(42)));
        assert!(cua_spaces_contract::names::is_pet_name(&s.generated_name));
        let other = generated_space_name(None);
        assert!(cua_spaces_contract::names::is_pet_name(&other) && valid_space_name(&other));
        let mut s = s;
        for _ in 0..2 {
            s = reduce(&s, &WizardAction::Next, &e);
        }
        let v = view(&s, &e);
        let placeholder = v
            .fields
            .iter()
            .find(|f| f.id == "name")
            .and_then(|f| f.placeholder.clone());
        assert_eq!(placeholder.as_deref(), Some("dapper-mole"));
        assert_eq!(v.space_name, "dapper-mole");
        let name_row = |v: &WizardView| {
            v.summary
                .iter()
                .find(|f| f.label == "Name")
                .map(|f| f.value.clone())
        };
        assert_eq!(name_row(&v).as_deref(), Some("dapper-mole"));
        assert_eq!(create_args(&v.plan).name.as_deref(), Some("dapper-mole"));
        assert_eq!(
            creating_text(&v.plan),
            "Creating dapper-mole. It appears in the list when it is ready."
        );
        let named = view(
            &reduce(
                &s,
                &WizardAction::SetName {
                    name: " dev ".into(),
                },
                &e,
            ),
            &e,
        );
        assert_eq!(name_row(&named).as_deref(), Some("dev"));
        assert_eq!(named.plan.name.as_deref(), Some("dev"));
        // An older state without one keeps the old words and lets the SDK
        // name it.
        let old = WizardState {
            generated_name: String::new(),
            ..s
        };
        let v = view(&old, &e);
        assert_eq!(name_row(&v).as_deref(), Some("Chosen automatically"));
        assert_eq!(v.plan.name, None);
    }

    // ---- the example prompts, per host (`first_prompts`) -----------------------

    use crate::first_prompts::{self as fp, Cap, FALLBACK, FirstPrompts, LIBRARY};

    fn prompts_for(env: &WizardEnv, os: SpaceOs) -> FirstPrompts {
        fp::choose_for(env, os)
    }

    fn example_ids(p: &FirstPrompts) -> Vec<&str> {
        p.examples.iter().map(|e| e.id.as_str()).collect()
    }

    fn card_ids(p: &FirstPrompts) -> Vec<&str> {
        p.suggestions.iter().map(|s| s.id.as_str()).collect()
    }

    /// A PC (Windows or Linux) as the app sees it after its probes.
    fn pc(arch: &str, backends: &[&str]) -> WizardEnv {
        WizardEnv {
            local_backends: Some(backends.iter().map(|b| b.to_string()).collect()),
            host_arch: Some(arch.into()),
            storage: Some(LocalStorage {
                reserve_bytes: 5 * GIB,
                lume: None,
                qemu: Some(vol(200, "/")),
                container: Some(vol(200, "/")),
                pulled: vec![],
                linux_runtime_download_bytes: 0,
            }),
            ..env()
        }
    }

    /// Every host profile the choice is tested on, with the os it runs.
    fn profiles() -> Vec<(&'static str, WizardEnv, SpaceOs)> {
        let mut mac_none = probed_mac(200, "arm64");
        mac_none.local_backends = Some(vec![]);
        mac_none.storage = None;
        let mut no_macos_room = probed_mac(30, "arm64");
        no_macos_room.local_backends = Some(vec!["lume".into(), "managed".into()]);
        let mut mac_vm = probed_mac(200, "arm64");
        mac_vm.local_backends = Some(vec![
            "lume".into(),
            "managed".into(),
            "containerization".into(),
        ]);
        vec![
            (
                "mac arm64 with macOS",
                probed_mac(200, "arm64"),
                SpaceOs::Macos,
            ),
            ("mac arm64 with microVM", mac_vm, SpaceOs::Macos),
            (
                "mac arm64 without room for macOS",
                no_macos_room,
                SpaceOs::Macos,
            ),
            ("mac intel", probed_mac(200, "x86_64"), SpaceOs::Macos),
            (
                "windows with qemu",
                pc("amd64", &["qemu", "docker"]),
                SpaceOs::Windows,
            ),
            (
                "windows without qemu",
                pc("amd64", &["docker"]),
                SpaceOs::Windows,
            ),
            (
                "linux with kvm",
                pc("amd64", &["qemu", "docker", "firecracker"]),
                SpaceOs::Linux,
            ),
            (
                "linux without kvm",
                pc("amd64", &["docker"]),
                SpaceOs::Linux,
            ),
            ("linux arm64", pc("arm64", &["docker"]), SpaceOs::Linux),
            ("no runtime read yet", env(), SpaceOs::Macos),
            ("no runtime at all", mac_none, SpaceOs::Macos),
        ]
    }

    #[test]
    fn the_examples_per_host_profile() {
        let by = |name: &str| {
            let (_, e, os) = profiles().into_iter().find(|p| p.0 == name).unwrap();
            prompts_for(&e, os)
        };
        const REAL: [&str; 3] = [FALLBACK, "trip-weekend", "two-space-load"];
        let with = |extra: &[&str]| -> Vec<String> {
            REAL.iter()
                .chain(extra.iter())
                .map(|s| s.to_string())
                .collect()
        };
        let ids = |p: &FirstPrompts| {
            example_ids(p)
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>()
        };
        // A Mac that can make a macOS Space, image not downloaded: the fast Linux job leads; the two-system one is still reachable.
        let mac = by("mac arm64 with macOS");
        assert!(mac.caps.macos && !mac.caps.windows && !mac.caps.macos_cached);
        assert_eq!(ids(&mac), with(&["cross-os-prices-macos"]));
        assert_eq!(
            card_ids(&mac),
            ["tests-linux-macos", "bug-macos", "order-tracking"]
        );
        let slow = mac
            .examples
            .iter()
            .find(|x| x.id == "cross-os-prices-macos")
            .unwrap();
        assert!(slow.why.ends_with("The first run downloads an image."));
        assert!(!mac.examples[0].why.contains("downloads an image"));
        // The macOS image is already downloaded: the two-system job leads and says nothing of a download.
        let mut cached = probed_mac(20, "arm64");
        cached.storage.as_mut().unwrap().pulled = vec!["ghcr.io/trycua/macos:26".into()];
        let c = prompts_for(&cached, SpaceOs::Macos);
        assert!(c.caps.macos_cached);
        assert_eq!(example_ids(&c)[0], "cross-os-prices-macos");
        assert!(!c.examples[0].why.contains("downloads an image"));
        // A Windows image already pulled leads on a PC.
        let mut wc = pc("amd64", &["qemu", "docker"]);
        wc.storage.as_mut().unwrap().pulled = vec!["ghcr.io/trycua/windows:2022".into()];
        assert_eq!(
            example_ids(&prompts_for(&wc, SpaceOs::Windows))[0],
            "cross-os-prices-windows"
        );
        // With microVMs too: ten Spaces at once is on offer.
        let vm = by("mac arm64 with microVM");
        assert!(vm.caps.kvm);
        assert_eq!(
            ids(&vm),
            with(&["fan-out-pricing", "cross-os-prices-macos"])
        );
        // No room for the macOS image, or an Intel Mac: no macOS example or card.
        for name in ["mac arm64 without room for macOS", "mac intel"] {
            let p = by(name);
            assert!(!p.caps.macos, "{name}");
            assert_eq!(ids(&p), with(&[]), "{name}");
            assert_eq!(
                card_ids(&p),
                ["order-tracking", "server-ui-load", "untrusted-pr"],
                "{name}"
            );
        }
        // A Windows PC with QEMU: Linux and Windows jobs are on offer.
        let win = by("windows with qemu");
        assert!(win.caps.windows);
        assert_eq!(ids(&win), with(&["cross-os-prices-windows"]));
        assert_eq!(
            card_ids(&win),
            ["tests-linux-windows", "bug-windows", "order-tracking"]
        );
        let nowin = by("windows without qemu");
        assert!(!nowin.caps.windows);
        assert_eq!(ids(&nowin), with(&[]));
        // Linux with and without KVM.
        let kvm = by("linux with kvm");
        assert!(kvm.caps.kvm);
        assert_eq!(example_ids(&kvm)[0], FALLBACK);
        let nokvm = by("linux without kvm");
        assert!(!nokvm.caps.kvm && !nokvm.caps.macos);
        // Nothing read yet, or no runtime: the fallback leads, alone with the plain Linux jobs.
        for name in ["no runtime read yet", "no runtime at all"] {
            let p = by(name);
            assert_eq!(ids(&p), with(&[]), "{name}");
            assert!(!p.caps.macos && !p.caps.windows && !p.caps.kvm, "{name}");
        }
    }

    #[test]
    fn the_lede_names_only_a_system_this_host_can_run() {
        const WIN: &str = "Reproduce this bug on a fresh Windows Space";
        const MAC: &str = "Reproduce this bug on a fresh macOS Space";
        const LIN: &str = "Reproduce this bug on a fresh Linux Space";
        for (name, e, os) in profiles() {
            let p = prompts_for(&e, os);
            let want = if p.caps.windows {
                WIN
            } else if p.caps.macos {
                MAC
            } else {
                LIN
            };
            assert_eq!(p.lede, want, "{name}");
            // Never a system the host cannot make.
            assert!(!p.lede.contains("Windows") || p.caps.windows, "{name}");
            assert!(!p.lede.contains("macOS") || p.caps.macos, "{name}");
        }
        let lede = |n: &str| {
            let (_, e, os) = profiles().into_iter().find(|p| p.0 == n).unwrap();
            prompts_for(&e, os).lede
        };
        assert_eq!(lede("mac arm64 with macOS"), MAC);
        assert_eq!(lede("windows with qemu"), WIN);
        assert_eq!(lede("linux with kvm"), WIN);
        for n in [
            "mac intel",
            "mac arm64 without room for macOS",
            "linux without kvm",
            "windows without qemu",
            "no runtime read yet",
        ] {
            assert_eq!(lede(n), LIN, "{n}");
        }
    }

    #[test]
    fn every_host_always_has_the_fallback_and_never_a_job_it_cannot_do() {
        for (name, e, os) in profiles() {
            let p = prompts_for(&e, os);
            assert!(
                p.examples[0].id == FALLBACK || p.caps.macos_cached || p.caps.windows_cached,
                "{name}"
            );
            assert!(p.examples.iter().any(|x| x.id == FALLBACK), "{name}");
            assert!(p.suggestions.len() >= 3, "{name}");
            for x in p
                .examples
                .iter()
                .map(|x| (&x.id, &x.needs))
                .chain(p.suggestions.iter().map(|s| (&s.id, &s.needs)))
            {
                for c in x.1 {
                    let ok = match c {
                        Cap::MacosSpace => p.caps.macos,
                        Cap::WindowsSpace => p.caps.windows,
                        Cap::Kvm => p.caps.kvm,
                        _ => true,
                    };
                    assert!(ok, "{name}: {} needs {c:?}", x.0);
                }
            }
            // The first example never needs a download: only an image already here leads.
            let lead = LIBRARY.iter().find(|e| e.id == p.examples[0].id).unwrap();
            let needs_image = (lead.needs.contains(&Cap::MacosSpace) && !p.caps.macos_cached)
                || (lead.needs.contains(&Cap::WindowsSpace) && !p.caps.windows_cached);
            assert!(!needs_image, "{name}");
        }
    }

    #[test]
    fn the_library_is_valid_for_a_real_host_and_its_tags_match_its_words() {
        let mut seen = std::collections::HashSet::new();
        for e in LIBRARY {
            assert!(seen.insert(e.id), "duplicate {}", e.id);
            let has = |c: Cap| e.needs.contains(&c);
            // Valid for at least one host profile.
            let fits_some = profiles().into_iter().any(|(_, env, os)| {
                let p = prompts_for(&env, os);
                e.needs.iter().all(|c| match c {
                    Cap::MacosSpace => p.caps.macos,
                    Cap::WindowsSpace => p.caps.windows,
                    Cap::Kvm => p.caps.kvm,
                    _ => true,
                })
            });
            assert!(fits_some, "{} fits no host profile", e.id);
            // Tags match the words.
            assert_eq!(
                has(Cap::MacosSpace),
                e.text.contains("macOS") || e.text.contains("Safari"),
                "{}",
                e.id
            );
            assert_eq!(
                has(Cap::WindowsSpace),
                e.text.contains("Windows") || e.text.contains("Edge"),
                "{}",
                e.id
            );
            assert_eq!(has(Cap::LinuxSpace), e.text.contains("Linux"), "{}", e.id);
            assert_eq!(has(Cap::Kvm), e.id == "fan-out-pricing", "{}", e.id);
            // A prompt the person completes ends with ': ' and is tagged for it; a copyable one is complete.
            assert_eq!(e.text.ends_with(": "), has(Cap::FillIn), "{}", e.id);
            // A login is always asked for through the Keyvault or the visible browser window, never typed to the agent.
            assert_eq!(has(Cap::Account), e.text.contains("Keyvault"), "{}", e.id);
            let asks_login = has(Cap::Account)
                || (e.text.contains("sign in") && !e.text.contains("not sign in"));
            if asks_login {
                assert!(
                    e.text.contains("browser window")
                        && e.text.contains("never ask me to type a password"),
                    "{}",
                    e.id
                );
            }
            // Real tasks, not a toy: no stand-in page that only gets fetched and described, and long enough to be specific.
            let l = e.text.to_lowercase();
            assert!(
                !l.contains("example.com")
                    && !l.contains("example.org")
                    && !l.contains("page's title")
                    && !l.contains("first sentence"),
                "{} is a toy page",
                e.id
            );
            assert!(
                e.text.len() >= 200,
                "{} is too short to be a real task",
                e.id
            );
            let does = [
                "compare",
                "write",
                "load test",
                "download",
                "reproduce",
                "build",
                "find out",
                "tell me",
                "research",
                "watch",
                "check",
                "fill in",
                "bring up",
                "run the job",
                "try an unfamiliar",
            ];
            assert!(
                does.iter().any(|w| l.contains(w)),
                "{} asks for no real work",
                e.id
            );
            // Never a made-up issue number, repository, vendor claim, brand of model or middle dot.
            assert!(
                !l.contains('#')
                    && !l.contains("issue ")
                    && !l.contains("github.com/")
                    && !e.text.contains('\u{b7}'),
                "{}",
                e.id
            );
            assert!(
                !l.contains("claude")
                    && !l.contains("gpt")
                    && !l.contains("openai")
                    && !l.contains("device"),
                "{}",
                e.id
            );
            assert!(
                fp::FAMILIES
                    .iter()
                    .any(|f| f.0 == e.family && !f.1.is_empty()),
                "{} has no provenance note",
                e.id
            );
            // Onboarding's one example sentence: only the bug-on-platform entries have one, naming exactly their system.
            assert_eq!(
                e.lede.is_empty(),
                e.family != "bug-on-platform",
                "{} lede",
                e.id
            );
            assert!(
                e.lede.is_empty() || has(Cap::MacosSpace) == e.lede.contains("macOS"),
                "{} lede",
                e.id
            );
            assert!(
                e.lede.is_empty() || has(Cap::WindowsSpace) == e.lede.contains("Windows"),
                "{} lede",
                e.id
            );
            assert!(!e.why.is_empty() && !e.title.is_empty() && !e.detail.is_empty());
        }
        assert!(fp::FAMILIES.len() >= 8 && fp::FAMILIES.len() <= 12);
        for (f, _) in fp::FAMILIES {
            assert!(
                LIBRARY.iter().any(|e| e.family == *f),
                "family {f} has no entry"
            );
        }
        // The fallback: Linux only, copyable, no login, a real task.
        let fb = LIBRARY.iter().find(|e| e.id == FALLBACK).unwrap();
        assert_eq!(fb.needs, &[Cap::LinuxSpace]);
        assert!(!fb.text.ends_with(": "));
    }

    #[test]
    fn direct_host_is_selectable_without_relay_or_clouds() {
        let direct_only = WizardEnv {
            default_location: Location::Local,
            local_available: true,
            local_reason: None,
            local_backends: Some(vec!["container".into()]),
            local_details: None,
            max_cpus: 8,
            host_arch: Some("arm64".into()),
            lume_source: None,
            linux_source: None,
            storage: None,
            clouds: vec![],
            hosts: vec![SpaceHost {
                id: "example-linux-host".into(),
                name: "example-linux-host".into(),
                via: "direct".into(),
                online: true,
                os: "linux".into(),
                limits: vec![],
                load: None,
            }],
            experiments: crate::experiments::Experiments::default(),
            gpus: None,
            name_seed: Some(1),
        };
        let state = initial(&direct_only);
        let linux_state = reduce(
            &state,
            &WizardAction::ChooseOs { os: SpaceOs::Linux },
            &direct_only,
        );
        let options = placement_options(&linux_state, &direct_only);
        let entry = options
            .iter()
            .find(|o| o.id == "host:example-linux-host")
            .expect("direct host offered for Linux without relay or clouds");
        assert!(entry.enabled);
        assert_eq!(entry.label, "example-linux-host");
        assert_eq!(entry.detail, "Over Tailscale or your network");

        let chosen = reduce(
            &linux_state,
            &WizardAction::ChoosePlacement {
                on: "host:example-linux-host".into(),
            },
            &direct_only,
        );
        let v = view(&chosen, &direct_only);
        assert!(v.can_continue);
        assert_eq!(v.placement_id, "host:example-linux-host");
        assert_eq!(create_args(&v.plan).on, "host:example-linux-host");

        // On a Linux direct host, macOS is listed as disabled ("not a Mac").
        let mac_state = reduce(
            &state,
            &WizardAction::ChooseOs { os: SpaceOs::Macos },
            &direct_only,
        );
        let mac_entry = placement_options(&mac_state, &direct_only)
            .into_iter()
            .find(|o| o.id == "host:example-linux-host")
            .unwrap();
        assert!(!mac_entry.enabled);
        assert!(mac_entry.label.contains("not a Mac"));
    }

    #[test]
    fn debug_output_never_holds_the_typed_token() {
        let shown = format!(
            "{:?}",
            WizardAction::SetToken {
                token: "hunter2".into()
            }
        );
        assert!(!shown.contains("hunter2"), "{shown}");
        let name = WizardAction::SetName {
            name: "Aurora".into(),
        };
        assert!(format!("{name:?}").contains("Aurora"));
    }
}
