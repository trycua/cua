//! Modal images, built in Cua Spaces.
//!
//! The client describes an image as layers: a Dockerfile fragment
//! (`FROM base`, `RUN ...`, `COPY ...`), the layers it builds on
//! (`base_images`), files to copy (`context_files`, a context mount) and
//! secrets for the build. The gateway turns each layer into a Cua
//! checkpoint:
//!
//! 1. A Space is made from the parent layer's checkpoint (or, for the first
//!    layer, from the Cua image its `FROM` maps to).
//! 2. The layer's instructions run in it as root through cua-spacesd
//!    (`RUN` in a shell, `COPY` of context files, `WORKDIR` making its
//!    directory, `ENV`/`WORKDIR`/`USER` tracked as image configuration).
//! 3. The Space is checkpointed as `modal-<spec hash>` and deleted.
//!
//! A sandbox started from the image is a fork of that checkpoint. Builds are
//! cached by the hash of the layer's spec and its parent's, so the same
//! `pip_install` costs a build once. Concurrent requests for one layer share
//! the build.
//!
//! `FROM` mapping: Cua images (`ghcr.io/trycua/...`, anything in
//! `images.json`) are used as they are; `python:<version>[-slim...]` becomes
//! Cua's Linux image with that Python (uv-managed, on `PATH` as `python`,
//! `python3` and `pip`); `ubuntu:*` and `debian:*` become Cua's Linux image;
//! anything else is an `ImageBuildError` that says so, because an arbitrary
//! OCI image does not carry cua-spacesd.

use crate::backend::{CreateSpec, Placement, Source};
use crate::modal::Modal;
use crate::modal::db::{Tags, now_s};
use crate::modal::dockerfile::{self, Exec, Instr};
use cua_image::pinned;
use cua_spaces::lines::LineSplitter;
use cua_spacesd_client::{Command, ProcessEvent, SpacesdClient};
use futures_util::FutureExt;
use futures_util::future::{BoxFuture, Shared};
use serde::{Deserialize, Serialize};
use sha2::Digest;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

/// Bump to invalidate every cached layer when the build logic changes.
pub const RECIPE_VERSION: u32 = 6;

pub type BuildFuture = Shared<BoxFuture<'static, Result<Arc<Built>, String>>>;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct CtxFile {
    pub filename: String,
    pub sha256: String,
}

/// What the client sent for one layer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct Spec {
    /// `docker_tag` -> image id of the layers this one builds on.
    pub base_images: Vec<(String, String)>,
    pub commands: Vec<String>,
    pub context_files: Vec<CtxFile>,
    pub context_mount_id: String,
    pub secret_ids: Vec<String>,
    pub registry_secret_id: String,
    pub build_args: BTreeMap<String, String>,
    pub builder_version: String,
    pub gpu: String,
    /// `Image.run_function`: the Function that builds the layer, its source
    /// and globals (the client's hash material), and its input.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub build_function_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub build_function_def: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub build_function_globals_sha: String,
    /// The Function's input (`FunctionInput`, encoded, in base64).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub build_function_input: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", content = "error", rename_all = "snake_case")]
pub enum Status {
    Pending,
    Building,
    Built,
    Failed(String),
}

/// What a built layer is: the checkpoint (or Cua image) a sandbox starts
/// from and the configuration the layer ended with.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct Built {
    /// The checkpoint holding the layer's filesystem.
    pub checkpoint: Option<String>,
    /// The Cua image to start from when there is no checkpoint (no layer
    /// changed the base).
    pub image: Option<String>,
    /// `FROM scratch`: nothing to run.
    pub scratch: bool,
    pub env: BTreeMap<String, String>,
    pub workdir: Option<String>,
    pub user: Option<String>,
    pub cmd: Option<Vec<String>>,
    pub entrypoint: Option<Vec<String>>,
    pub shell: Option<Vec<String>>,
    pub python: Option<String>,
    pub exposed: Vec<String>,
    /// A filesystem snapshot: start fresh from the disk, not the memory.
    #[serde(default)]
    pub reboot: bool,
    /// A directory snapshot: a tar (SHA-256 in the blob store) of the
    /// directory, mounted into a sandbox with `mount_image`.
    #[serde(default)]
    pub dir_tar: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageRec {
    pub id: String,
    pub key_id: String,
    pub created_at: f64,
    pub spec: Spec,
    pub hash: String,
    pub status: Status,
    #[serde(default)]
    pub built: Option<Built>,
    #[serde(default)]
    pub tags: Tags,
    /// When a snapshot image expires (`ttl`); `None`: never.
    #[serde(default)]
    pub expires_at: Option<f64>,
}

/// The cache key of a layer: its spec, its parents' keys and the recipe
/// version. Secret and mount contents are part of it.
pub fn spec_hash(spec: &Spec, parents: &[String], extra: &[String]) -> String {
    let mut h = sha2::Sha256::new();
    let v = serde_json::json!({
        "recipe": RECIPE_VERSION,
        // The preludes are part of what a layer contains.
        "preludes": hex::encode(sha2::Sha256::digest(format!(
            "{}{}{}",
            plain_distro_script(),
            python_script("3"),
            micromamba_script("").unwrap_or_default(),
        ))),
        "commands": spec.commands,
        "context": spec.context_files,
        "mount": spec.context_mount_id,
        "args": spec.build_args,
        "parents": parents,
        "extra": extra,
        "gpu": spec.gpu,
        "build_function": [spec.build_function_def, spec.build_function_globals_sha, spec.build_function_input],
    });
    h.update(v.to_string().as_bytes());
    hex::encode(h.finalize())
}

/// Most of one build's output that is kept, counting what each line costs
/// however short it is. The commands of a build print what they like, and
/// every sandbox shares this process.
const MAX_LOG: usize = 16 << 20;

/// The last lines of a build, which its error shows.
const TAIL_LINES: usize = 12;

/// The kept lines of a [`BuildLog`].
#[derive(Default)]
struct Lines {
    /// From the start, up to [`MAX_LOG`]: a reader's index stays valid.
    kept: Vec<String>,
    /// What `kept` costs.
    bytes: usize,
    /// `kept` is full and says so.
    full: bool,
    /// The last [`TAIL_LINES`], kept or not.
    tail: VecDeque<String>,
}

/// A layer's build log: lines, a change signal, and the outcome.
pub struct BuildLog {
    lines: Mutex<Lines>,
    tx: watch::Sender<usize>,
    outcome: Mutex<Option<Result<(), String>>>,
}

impl BuildLog {
    pub fn new() -> Arc<BuildLog> {
        let (tx, _) = watch::channel(0);
        Arc::new(BuildLog {
            lines: Mutex::default(),
            tx,
            outcome: Mutex::new(None),
        })
    }

    pub fn push(&self, line: impl Into<String>) {
        let line = line.into();
        let mut l = self.lines.lock().expect("log");
        if l.tail.len() == TAIL_LINES {
            l.tail.pop_front();
        }
        l.tail.push_back(line.clone());
        if l.full {
            return;
        }
        l.bytes += line.len() + size_of::<String>();
        if l.bytes > MAX_LOG {
            l.full = true;
            l.kept.push(format!(
                "(the build printed more than {} MiB: the rest is not kept)",
                MAX_LOG >> 20
            ));
        } else {
            l.kept.push(line);
        }
        let _ = self.tx.send(l.kept.len());
    }

    pub fn finish(&self, r: Result<(), String>) {
        *self.outcome.lock().expect("log") = Some(r);
        let _ = self.tx.send(usize::MAX);
    }

    pub fn outcome(&self) -> Option<Result<(), String>> {
        self.outcome.lock().expect("log").clone()
    }

    pub fn lines_from(&self, from: usize) -> Vec<String> {
        let l = self.lines.lock().expect("log");
        l.kept
            .get(from..)
            .map(<[String]>::to_vec)
            .unwrap_or_default()
    }

    /// The last lines, whatever came before them.
    pub fn tail(&self) -> String {
        let l = self.lines.lock().expect("log");
        Vec::from_iter(l.tail.iter().map(String::as_str)).join("\n")
    }

    pub fn is_empty(&self) -> bool {
        self.lines.lock().expect("log").kept.is_empty()
    }

    pub fn subscribe(&self) -> watch::Receiver<usize> {
        self.tx.subscribe()
    }
}

/// How a `FROM` reference maps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Base {
    /// A Cua image that carries cua-spacesd.
    Cua(String),
    /// Cua's Linux image, with this Python on `PATH` (`python:<v>`).
    Python(String),
    /// Cua's Linux image (`ubuntu:*`, `debian:*`).
    Distro,
    /// Cua's Linux image with micromamba (`mambaorg/micromamba:<v>`, what
    /// `Image.micromamba` starts from).
    Micromamba(String),
    Scratch,
}

/// What a stock `ubuntu`/`debian`/`python` image has for apt: the distribution's
/// own sources only.
const PLAIN_DISTRO_HEAD: &str = r#"for f in /etc/apt/sources.list.d/*; do
  case "$f" in */ubuntu.sources|*/debian.sources) ;; *) rm -f -- "$f" ;; esac
done
rm -f /var/lib/apt/lists/*docker* /var/lib/apt/lists/*mozilla* /var/lib/apt/lists/*launchpad* 2>/dev/null || true
"#;

/// A VM disk whose cloud-init could not name the release wrote `UNAVAILABLE` suites; name them.
pub const FIX_APT_SOURCES: &str = r#"# A VM disk's cloud-init could not name the release when it wrote the sources: suites read UNAVAILABLE.
if grep -qs UNAVAILABLE /etc/apt/sources.list.d/ubuntu.sources /etc/apt/sources.list; then
  C="$(. /etc/os-release 2>/dev/null; echo "${VERSION_CODENAME:-}")"
  if [ -z "$C" ]; then
    case "$(. /etc/os-release 2>/dev/null; echo "${VERSION_ID:-}")" in
      26.04) C=resolute;; 25.10) C=questing;; 25.04) C=plucky;; 24.10) C=oracular;; 24.04) C=noble;; 22.04) C=jammy;; 20.04) C=focal;;
    esac
  fi
  [ -z "$C" ] || sed -i "s/UNAVAILABLE/$C/g" /etc/apt/sources.list.d/ubuntu.sources /etc/apt/sources.list 2>/dev/null || true
fi
"#;

/// The prelude of a stock-distribution base.
fn plain_distro_script() -> String {
    format!("{PLAIN_DISTRO_HEAD}{FIX_APT_SOURCES}exit 0\n")
}

/// `pickle.dumps(((), {}), protocol=4)`: the arguments of a build function
/// given none.
const NO_ARGS_PICKLE: &[u8] = b"\x80\x04\x95\x06\x00\x00\x00\x00\x00\x00\x00)}\x94\x86\x94.";

/// The pseudo App a layer's build logs belong to, and its task.
pub fn build_app_id(image_id: &str) -> String {
    format!("ap-ib-{image_id}")
}

pub fn build_task_id(image_id: &str) -> String {
    format!("ta-ib-{image_id}")
}

fn now_ns() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

/// Maps a `FROM` reference (see the module docs).
pub fn classify_base(
    reference: &str,
    map: &std::collections::HashMap<String, String>,
) -> Result<Base, String> {
    let r = reference.trim();
    if r.eq_ignore_ascii_case("scratch") {
        return Ok(Base::Scratch);
    }
    if let Some(t) = map.get(r) {
        return Ok(Base::Cua(t.clone()));
    }
    if r.starts_with("ghcr.io/trycua/") {
        return Ok(Base::Cua(r.to_string()));
    }
    let short = r
        .strip_prefix("docker.io/library/")
        .or_else(|| r.strip_prefix("index.docker.io/library/"))
        .or_else(|| r.strip_prefix("docker.io/"))
        .unwrap_or(r);
    let (name, tag) = short.split_once(':').unwrap_or((short, "latest"));
    let name = name.split('@').next().unwrap_or(name);
    match name {
        "python" => Ok(Base::Python(python_version(tag))),
        "ubuntu" | "debian" => Ok(Base::Distro),
        "mambaorg/micromamba" => Ok(Base::Micromamba(python_version(tag))),
        _ => Err(format!(
            "the base image {r:?} cannot run on Cua Spaces: an arbitrary container image does not carry cua-spacesd. Use a Cua image (`ghcr.io/trycua/...`), `python:<version>`, `ubuntu:<version>` or `debian:<version>`, or map {r:?} to a Cua image in images.json in the gateway directory"
        )),
    }
}

/// The Python version in a `python:` tag: `3.12.7-slim-bookworm` is
/// `3.12.7`; a tag without a version (`slim`, `latest`) is `3`.
pub fn python_version(tag: &str) -> String {
    let v: String = tag
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    let v = v.trim_matches('.').to_string();
    if v.is_empty() { "3".into() } else { v }
}

/// The Python version of Modal's `python-build-standalone.<release>.<version>-gnu`
/// mount name (`3.11.5`; free-threaded builds end in `t`).
pub fn standalone_python_version(mount_name: &str) -> Option<String> {
    let rest = mount_name.strip_prefix("python-build-standalone.")?;
    let (_, v) = rest.split_once('.')?;
    let v = v.strip_suffix("-gnu").unwrap_or(v);
    let ok = !v.is_empty()
        && v.chars()
            .all(|c| c.is_ascii_digit() || c == '.' || c == 't');
    ok.then(|| v.to_string())
}

/// Shell for installing Python `v` with uv and putting it first on PATH.
pub fn python_script(v: &str) -> String {
    let minor: String = {
        let parts: Vec<&str> = v.split('.').collect();
        match parts.as_slice() {
            [a, b, ..] => format!("{a}.{b}"),
            [a] => a.to_string(),
            [] => "3".into(),
        }
    };
    let install_uv = pinned::install_uv("");
    format!(
        r#"set -e
V='{v}'
# A python:* image's pip installs freely; distribution Pythons mark themselves externally managed.
rm -f /usr/lib/python3*/EXTERNALLY-MANAGED 2>/dev/null || true
if [ -x /usr/local/bin/python ] && /usr/local/bin/python -c "import sys; v='{minor}'.split('.'); sys.exit(0 if all(a == str(b) for a, b in zip(v, sys.version_info[:len(v)])) else 1)" 2>/dev/null; then
  # A distribution's python3 (apt-managed pip) is not what a python:* image has: install uv's.
  case "$(readlink -f /usr/local/bin/python)" in /usr/bin/*|/bin/*) ;; *) exit 0 ;; esac
fi
export UV_PYTHON_INSTALL_DIR=/opt/uv-python
{install_uv}
uv python install "$V"
P="$(uv python find --managed-python "$V")"
# What a python:* image has: the interpreter lives under /usr/local, so pip's console scripts
# (`jupyter`, `uvicorn`, ...) land in /usr/local/bin, on PATH. Copy the build's tree there.
ROOT="$(dirname "$(dirname "$(readlink -f "$P")")")"
cp -a "$ROOT"/. /usr/local/
find /usr/local/lib -maxdepth 2 -name EXTERNALLY-MANAGED -delete 2>/dev/null || true
B=/usr/local/bin
[ -e $B/python{minor} ] || ln -sf "$P" $B/python{minor}
for n in python python3; do ln -sf $B/python{minor} $B/$n; done
$B/python{minor} -m ensurepip --upgrade >/dev/null 2>&1 || true
[ -e $B/pip3 ] && ln -sf $B/pip3 $B/pip || true
[ -e $B/pip ] || printf '#!/bin/sh\nexec %s -m pip "$@"\n' $B/python{minor} > $B/pip && chmod +x $B/pip
python --version
"#
    )
}

/// Shell for what `mambaorg/micromamba` carries: the `micromamba` binary
/// and the scripts Modal's micromamba images build with (`SHELL
/// ["/usr/local/bin/_dockerfile_shell.sh"]`, which runs a command with the
/// base environment active).
///
/// Fails for a version whose binary is not pinned.
pub fn micromamba_script(v: &str) -> Result<String, String> {
    // `3` is [`python_version`]'s reading of a tag without a version.
    let tag = if v.is_empty() || v == "3" {
        "latest"
    } else {
        v
    };
    let install = pinned::install_micromamba(tag).map_err(|e| e.to_string())?;
    Ok(format!(
        r#"set -e
{install}
mkdir -p /opt/conda /usr/local/bin
cat > /usr/local/bin/_activate_current_env.sh <<'EOS'
eval "$(micromamba shell hook --shell=bash)"
micromamba activate "${{ENV_NAME:-base}}"
EOS
cat > /usr/local/bin/_dockerfile_shell.sh <<'EOS'
#!/bin/bash
if [ "${{MAMBA_DOCKERFILE_ACTIVATE:-0}}" = 1 ]; then source /usr/local/bin/_activate_current_env.sh; fi
exec /bin/bash -c "$*"
EOS
chmod 0755 /usr/local/bin/_dockerfile_shell.sh
"#
    ))
}

fn log_lines(log: &BuildLog, lines: impl IntoIterator<Item = String>) {
    for l in lines {
        log.push(l.trim_end_matches(['\n', '\r']));
    }
}

impl Modal {
    pub fn image(&self, id: &str) -> Option<ImageRec> {
        self.db.read(|d| d.images.get(id).cloned())
    }

    /// Spec of one `Image` message; context file data goes to the blob
    /// store. Fails when a base image id is unknown.
    pub fn spec_of(
        &self,
        img: &crate::modal::pb::api::Image,
        builder_version: &str,
        build_function_id: &str,
    ) -> Result<Spec, String> {
        let mut context_files = Vec::new();
        for f in &img.context_files {
            let sha = self.blobs.put_sha(None, &f.data)?;
            context_files.push(CtxFile {
                filename: f.filename.clone(),
                sha256: sha,
            });
        }
        Ok(Spec {
            base_images: img
                .base_images
                .iter()
                .map(|b| (b.docker_tag.clone(), b.image_id.clone()))
                .collect(),
            commands: img.dockerfile_commands.clone(),
            context_files,
            context_mount_id: img.context_mount_id.clone(),
            secret_ids: img.secret_ids.clone(),
            registry_secret_id: img
                .image_registry_config
                .as_ref()
                .map(|c| c.secret_id.clone())
                .unwrap_or_default(),
            build_args: img
                .build_args
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            builder_version: builder_version.to_string(),
            gpu: img
                .gpu_config
                .as_ref()
                .map(|g| g.gpu_type.clone())
                .unwrap_or_default(),
            build_function_id: build_function_id.to_string(),
            build_function_def: img
                .build_function
                .as_ref()
                .map(|b| b.definition.clone())
                .unwrap_or_else(|| img.build_function_def.clone()),
            build_function_globals_sha: {
                let g = img
                    .build_function
                    .as_ref()
                    .map(|b| b.globals.clone())
                    .unwrap_or_else(|| img.build_function_globals.clone());
                if g.is_empty() {
                    String::new()
                } else {
                    hex::encode(sha2::Sha256::digest(&g))
                }
            },
            build_function_input: img
                .build_function
                .as_ref()
                .and_then(|b| b.input.as_ref())
                .map(|i| {
                    use base64::Engine;
                    use prost::Message;
                    base64::engine::general_purpose::STANDARD.encode(i.encode_to_vec())
                })
                .unwrap_or_default(),
        })
    }

    /// The hash of a spec given the layers it builds on.
    pub fn hash_of(&self, key_id: &str, spec: &Spec) -> String {
        let parents: Vec<String> = spec
            .base_images
            .iter()
            .map(|(tag, id)| {
                format!(
                    "{tag}={}",
                    self.image(id).map(|r| r.hash).unwrap_or_else(|| id.clone())
                )
            })
            .collect();
        // Mount files and secrets are part of what the layer contains.
        let mut extra = vec![key_id.to_string()];
        // A layer built on a stock distribution base holds whatever Cua image
        // that base maps to: another default image is another layer.
        extra.push(format!("base:{}", self.base_image()));
        if let Some(m) = self
            .db
            .read(|d| d.mounts.get(&spec.context_mount_id).cloned())
        {
            extra.push(format!("mountname:{:?}", m.name));
            for f in &m.files {
                extra.push(format!("mount:{}:{}:{:?}", f.filename, f.sha256, f.mode));
            }
        }
        for sid in &spec.secret_ids {
            if let Some(s) = self.db.read(|d| d.secrets.get(sid).cloned()) {
                extra.push(format!(
                    "secret:{}",
                    hex::encode(sha2::Sha256::digest(
                        serde_json::to_vec(&s.env).unwrap_or_default()
                    ))
                ));
            }
        }
        spec_hash(spec, &parents, &extra)
    }

    /// Builds (or finds built) the image `id`: a shared future per layer.
    pub fn ensure_image(
        self: &Arc<Self>,
        id: String,
    ) -> BoxFuture<'static, Result<Arc<Built>, String>> {
        let me = self.clone();
        async move {
            let rec = me
                .image(&id)
                .ok_or_else(|| format!("image {id} not found"))?;
            if rec.status == Status::Built
                && let Some(b) = &rec.built
                && me.layer_present(&rec.key_id, b).await
            {
                return Ok(Arc::new(b.clone()));
            }
            let fut = {
                let mut builds = me.live.builds.lock().await;
                if let Some(f) = builds.get(&rec.hash) {
                    f.clone()
                } else {
                    // A task of its own: the build goes on when those who
                    // wait for it leave, and its entry goes however it ends.
                    let m2 = me.clone();
                    let id2 = id.clone();
                    let hash = rec.hash.clone();
                    let task = tokio::spawn(async move {
                        let (m3, id3) = (m2.clone(), id2.clone());
                        let built = tokio::spawn(async move { m3.build_image(&id3).await }).await;
                        let r = match built {
                            Ok(r) => r.map(Arc::new),
                            Err(_) => {
                                let e = "the image build stopped unexpectedly".to_string();
                                m2.set_status(&id2, Status::Failed(e.clone()), None);
                                m2.build_log(&id2).await.finish(Err(e.clone()));
                                Err(e)
                            }
                        };
                        m2.live.builds.lock().await.remove(&hash);
                        r
                    });
                    let f: BuildFuture = async move {
                        task.await
                            .unwrap_or_else(|_| Err("the gateway is stopping".into()))
                    }
                    .boxed()
                    .shared();
                    builds.insert(rec.hash.clone(), f.clone());
                    f
                }
            };
            fut.await
        }
        .boxed()
    }

    /// Whether a built layer's checkpoint still exists.
    async fn layer_present(&self, key_id: &str, b: &Built) -> bool {
        let Some(cp) = &b.checkpoint else { return true };
        let who = self.identity_of_key(key_id).await;
        match self.backend.checkpoints(&who).await {
            Ok(list) => list.iter().any(|c| &c.name == cp),
            // Cannot tell: assume it is there and let the fork say.
            Err(_) => true,
        }
    }

    pub async fn identity_of_key(&self, key_id: &str) -> crate::backend::Identity {
        let keys = self.keys.read().await;
        keys.keys
            .iter()
            .find(|k| k.id() == key_id)
            .map(|k| crate::backend::Identity {
                daemon: k.daemon.clone(),
                token: k.token.clone(),
            })
            .unwrap_or_default()
    }

    fn set_status(&self, id: &str, status: Status, built: Option<Built>) {
        self.db.write(|d| {
            if let Some(r) = d.images.get_mut(id) {
                r.status = status;
                if built.is_some() {
                    r.built = built;
                }
            }
        });
    }

    /// The build's output as the logs of the layer's pseudo builder App, which
    /// is how the client reads it (`Image.logs`, `ImageBuildChainGet`).
    fn record_build_log(&self, id: &str, log: &Arc<BuildLog>, started_ns: u64) {
        let app = build_app_id(id);
        let task = build_task_id(id);
        let mut g = self.app_logs.lock().expect("app logs");
        let v = g.entry(app.clone()).or_default();
        v.clear();
        for (i, line) in log.lines_from(0).into_iter().enumerate() {
            v.push(crate::modal::containers::AppLogLine {
                // A microsecond apart: the client reads times as float seconds.
                at_ns: started_ns + 2_000 + 1_000 * i as u64,
                fd: 0,
                text: format!("{line}\n"),
                function_id: String::new(),
                task_id: task.clone(),
            });
        }
        let last = v.last().map_or(started_ns, |l| l.at_ns);
        self.build_spans
            .lock()
            .expect("build spans")
            .insert(id.to_string(), (started_ns, now_ns().max(last + 2_000)));
    }

    pub async fn build_log(&self, id: &str) -> Arc<BuildLog> {
        self.live
            .build_logs
            .lock()
            .await
            .entry(id.to_string())
            .or_insert_with(BuildLog::new)
            .clone()
    }

    /// A log for a build that starts again: one with an outcome is over.
    pub async fn renew_build_log(&self, id: &str) {
        let mut logs = self.live.build_logs.lock().await;
        if logs.get(id).is_some_and(|l| l.outcome().is_some()) {
            logs.remove(id);
        }
    }

    async fn build_image(self: &Arc<Self>, id: &str) -> Result<Built, String> {
        let log = self.build_log(id).await;
        self.set_status(id, Status::Building, None);
        let started = now_ns();
        let r = self.build_layer(id, &log).await;
        self.record_build_log(id, &log, started);
        match &r {
            Ok(b) => {
                self.set_status(id, Status::Built, Some(b.clone()));
                log.finish(Ok(()));
            }
            Err(e) => {
                log.push(format!("Build failed: {e}"));
                self.set_status(id, Status::Failed(e.clone()), None);
                log.finish(Err(e.clone()));
            }
        }
        r
    }

    async fn build_layer(self: &Arc<Self>, id: &str, log: &Arc<BuildLog>) -> Result<Built, String> {
        let rec = self.image(id).ok_or("image vanished")?;
        let spec = rec.spec.clone();
        if !spec.build_function_id.is_empty() {
            return self.build_with_function(&rec, &spec, log).await;
        }
        let text = spec.commands.join("\n");
        let instrs = dockerfile::parse(&text).map_err(|e| e.to_string())?;
        let Some(Instr::From { reference, .. }) = instrs.first() else {
            return Err("an image layer must start with FROM".into());
        };
        let stages = instrs
            .iter()
            .filter(|i| matches!(i, Instr::From { .. }))
            .count();
        if stages > 1 {
            return Err("multi-stage Dockerfiles are not supported in image layers yet".into());
        }
        // The starting point.
        let mut state = Built::default();
        let (mut source, mut checkpoint_in): (Option<Source>, Option<String>) = (None, None);
        let mut python_prelude: Option<String> = None;
        let mut mamba_prelude: Option<String> = None;
        let mut plain_distro = false;
        if let Some((_, parent_id)) = spec.base_images.iter().find(|(t, _)| t == reference) {
            let parent = self.ensure_image(parent_id.clone()).await?;
            state = (*parent).clone();
            match (&parent.checkpoint, &parent.image) {
                (Some(cp), _) => {
                    source = Some(Source::Checkpoint(cp.clone()));
                    checkpoint_in = Some(cp.clone());
                }
                (None, Some(img)) => source = Some(Source::Image(Some(img.clone()))),
                (None, None) if parent.scratch => {}
                (None, None) => {
                    source = Some(Source::Image(Some(self.base_image())));
                }
            }
        } else {
            match classify_base(reference, &self.cfg.image_map)? {
                Base::Cua(img) => {
                    state.image = Some(img.clone());
                    source = Some(Source::Image(Some(img)));
                }
                Base::Python(v) => {
                    plain_distro = true;
                    state.python = Some(v.clone());
                    python_prelude = Some(v);
                    source = Some(Source::Image(Some(self.base_image())));
                }
                Base::Distro => {
                    plain_distro = true;
                    source = Some(Source::Image(Some(self.base_image())))
                }
                Base::Micromamba(v) => {
                    plain_distro = true;
                    mamba_prelude = Some(v);
                    source = Some(Source::Image(Some(self.base_image())));
                    // What the micromamba image sets.
                    state
                        .env
                        .insert("MAMBA_ROOT_PREFIX".into(), "/opt/conda".into());
                    state
                        .env
                        .insert("MAMBA_EXE".into(), "/usr/local/bin/micromamba".into());
                    state.env.insert("ENV_NAME".into(), "base".into());
                    state.env.insert(
                        "PATH".into(),
                        "/opt/conda/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into(),
                    );
                }
                Base::Scratch => state.scratch = true,
            }
        }
        // Does anything here change the filesystem?
        let mutates = python_prelude.is_some()
            || mamba_prelude.is_some()
            || plain_distro
            || instrs
                .iter()
                .any(|i| matches!(i, Instr::Run(_) | Instr::Copy(_)))
            // `Image.workdir` is a layer of its own. `FROM scratch` has
            // nothing to make the directory with.
            || (source.is_some() && instrs.iter().any(|i| matches!(i, Instr::Workdir(_))));
        let mut envs: BTreeMap<String, String> = state.env.clone();
        let mut args: BTreeMap<String, String> = BTreeMap::new();
        let mut declared: BTreeMap<String, Option<String>> = BTreeMap::new();
        let mut workdir = state.workdir.clone().unwrap_or_else(|| "/".into());
        let mut user = state.user.clone().unwrap_or_default();
        let mut shell = state
            .shell
            .clone()
            .unwrap_or_else(|| vec!["/bin/sh".into(), "-c".into()]);

        // The build environment: secrets as environment variables.
        let mut secret_env = BTreeMap::new();
        for sid in &spec.secret_ids {
            if let Some(s) = self.secret_of_key(&rec.key_id, sid) {
                secret_env.extend(s.env);
            }
        }

        let mut space: Option<BuildSpace> = None;
        if mutates {
            let src = source
                .clone()
                .ok_or("this layer has nothing to run in (FROM scratch)")?;
            log.push(format!(
                "Creating the build Space from {}",
                match &src {
                    Source::Checkpoint(c) => format!("checkpoint {c}"),
                    Source::Image(Some(i)) => format!("image {i}"),
                    Source::Image(None) => "the default Cua image".into(),
                }
            ));
            space = Some(self.open_build_space(&rec.key_id, id, src).await?);
        }
        let total = instrs.len();
        let result: Result<(), String> = async {
            if plain_distro && let Some(sp) = &space {
                // A stock distribution image has only the distribution's own
                // package sources; the Cua image also carries third-party ones
                // (whose outage fails `apt-get update`), so they are dropped.
                sp.run(
                    &["/bin/sh".into(), "-c".into(), plain_distro_script()],
                    &BTreeMap::new(),
                    "/",
                    "root",
                    log,
                )
                .await
                .map_err(|e| format!("preparing the base image failed (exit {e})"))?;
            }
            if let (Some(v), Some(sp)) = (&python_prelude, &space) {
                log.push(format!("Installing Python {v}"));
                sp.run(
                    &["/bin/sh".into(), "-c".into(), python_script(v)],
                    &BTreeMap::new(),
                    "/",
                    "root",
                    log,
                )
                .await
                .map_err(|e| format!("installing Python {v} failed: {e}"))?;
            }
            if let (Some(v), Some(sp)) = (&mamba_prelude, &space) {
                log.push(format!("Installing micromamba {v}"));
                sp.run(
                    &["/bin/sh".into(), "-c".into(), micromamba_script(v)?],
                    &BTreeMap::new(),
                    "/",
                    "root",
                    log,
                )
                .await
                .map_err(|e| format!("installing micromamba {v} failed: {e}"))?;
            }
            for (n, ins) in instrs.iter().enumerate() {
                let step = n + 1;
                match ins {
                    Instr::From { reference, .. } => {
                        log.push(format!("Step {step}/{total} : FROM {reference}"));
                    }
                    Instr::Arg { name, default } => {
                        log.push(format!("Step {step}/{total} : ARG {name}"));
                        declared.insert(name.clone(), default.clone());
                        let default = default
                            .as_ref()
                            .map(|d| dockerfile::expand(d, &scope(&envs, &args)));
                        if let Some(v) = spec.build_args.get(name).cloned().or(default) {
                            args.insert(name.clone(), v);
                        }
                    }
                    Instr::Env(kv) => {
                        log.push(format!("Step {step}/{total} : ENV"));
                        for (k, v) in kv {
                            let scope = scope(&envs, &args);
                            envs.insert(k.clone(), dockerfile::expand(v, &scope));
                        }
                    }
                    Instr::Workdir(w) => {
                        log.push(format!("Step {step}/{total} : WORKDIR {w}"));
                        let w = dockerfile::expand(w, &scope(&envs, &args));
                        workdir = if w.starts_with('/') {
                            w
                        } else {
                            format!("{}/{}", workdir.trim_end_matches('/'), w)
                        };
                        if let Some(sp) = &space {
                            sp.make_workdir(&workdir, &user, log).await?;
                        }
                    }
                    Instr::User(u) => {
                        log.push(format!("Step {step}/{total} : USER {u}"));
                        user = dockerfile::expand(u, &scope(&envs, &args));
                    }
                    Instr::Shell(s) => {
                        log.push(format!("Step {step}/{total} : SHELL"));
                        shell = s.clone();
                    }
                    Instr::Cmd(e) => {
                        log.push(format!("Step {step}/{total} : CMD"));
                        state.cmd = Some(argv_of(e, &shell));
                    }
                    Instr::Entrypoint(e) => {
                        log.push(format!("Step {step}/{total} : ENTRYPOINT"));
                        state.entrypoint = Some(argv_of(e, &shell));
                        // A new ENTRYPOINT resets the CMD, as in Docker.
                        state.cmd = None;
                    }
                    Instr::Expose(p) => {
                        log.push(format!("Step {step}/{total} : EXPOSE {}", p.join(" ")));
                        state.exposed.extend(p.iter().cloned());
                    }
                    Instr::Label(_)
                    | Instr::Volume(_)
                    | Instr::StopSignal(_)
                    | Instr::Healthcheck(_) => {
                        log.push(format!("Step {step}/{total} : (recorded)"));
                    }
                    Instr::Run(e) => {
                        let sp = space.as_ref().ok_or("no build Space")?;
                        let mut env = envs.clone();
                        env.extend(args.clone());
                        env.extend(secret_env.clone());
                        let argv = match e {
                            Exec::Shell(line) => {
                                log.push(format!("Step {step}/{total} : RUN {line}"));
                                let mut a = shell.clone();
                                a.push(line.clone());
                                a
                            }
                            Exec::Argv(v) => {
                                log.push(format!("Step {step}/{total} : RUN {v:?}"));
                                v.clone()
                            }
                        };
                        let who = if user.is_empty() {
                            "root"
                        } else {
                            user.as_str()
                        };
                        sp.run(&argv, &env, &workdir, who, log)
                            .await
                            .map_err(|code| {
                                format!(
                                    "The command '{}' returned a non-zero code: {code}\n{}",
                                    argv.join(" "),
                                    log.tail()
                                )
                            })?;
                    }
                    Instr::Copy(c) => {
                        let sp = space.as_ref().ok_or("no build Space")?;
                        log.push(format!(
                            "Step {step}/{total} : {} {} {}",
                            if c.add { "ADD" } else { "COPY" },
                            c.sources.join(" "),
                            c.dest
                        ));
                        self.copy_into(sp, &spec, c, &envs, &args, &workdir, log)
                            .await?;
                    }
                }
            }
            Ok(())
        }
        .await;
        if let Err(e) = result {
            if let Some(sp) = space {
                sp.discard().await;
            }
            return Err(e);
        }
        state.env = envs;
        state.workdir = (workdir != "/").then_some(workdir).or(state.workdir);
        state.user = (!user.is_empty()).then_some(user);
        state.shell = Some(shell);
        if let Some(sp) = space {
            let cp = format!("modal-{}", &rec.hash[..20]);
            log.push(format!("Saving the layer as checkpoint {cp}"));
            let saved = sp.checkpoint_as(&cp).await;
            sp.discard().await;
            saved?;
            state.checkpoint = Some(cp);
            state.image = None;
        } else {
            state.checkpoint = checkpoint_in;
        }
        log.push("Image build succeeded");
        Ok(state)
    }

    pub async fn open_build_space(
        self: &Arc<Self>,
        key_id: &str,
        image_id: &str,
        source: Source,
    ) -> Result<BuildSpace, String> {
        let who = self.identity_of_key(key_id).await;
        let name = format!("modal-build-{}", image_id.to_ascii_lowercase());
        let created = self
            .backend
            .create(
                &who,
                CreateSpec {
                    name,
                    source,
                    env: Default::default(),
                    internet: true,
                    place: Placement::default(),
                },
            )
            .await
            .map_err(|e| format!("could not start a build Space: {e}"))?;
        let client = match self.backend.spacesd(&who, &created.name).await {
            Ok(c) => c,
            Err(e) => {
                let _ = self.backend.delete(&who, &created.name).await;
                return Err(format!("could not reach the build Space: {e}"));
            }
        };
        let driver = self.live.drivers.of(&created.name, &client).await;
        Ok(BuildSpace {
            dry_run: self.cfg.dry_run_builds,
            m: self.clone(),
            who,
            name: created.name,
            client,
            driver,
        })
    }
}

fn scope(
    env: &BTreeMap<String, String>,
    args: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut s = args.clone();
    s.extend(env.clone());
    s
}

fn argv_of(e: &Exec, shell: &[String]) -> Vec<String> {
    match e {
        Exec::Argv(v) => v.clone(),
        Exec::Shell(line) => {
            let mut a = shell.to_vec();
            a.push(line.clone());
            a
        }
    }
}

/// What [`WORKDIR_SCRIPT`] and [`COPY_SCRIPT`] begin with: takes the owner (or
/// empty) off the arguments and defines `make_dir`, which makes a directory and
/// those on the way to it. The ones it makes get the owner; one that is there
/// already, such as `/etc`, keeps its own.
const MAKE_DIR: &str = r#"
set -e
umask 022
owner="$1"; shift
# Without a group: the user's own, or the one of the same number.
case "$owner" in
  ''|*:*) ;;
  *[!0-9]*) owner="$owner:";;
  *) owner="$owner:$owner";;
esac
make_dir() {
  if [ -d "$1" ]; then return 0; fi
  make_dir "$(dirname -- "$1")"
  # `new/..` is there once `new` is.
  if [ -d "$1" ]; then return 0; fi
  mkdir -- "$1"
  if [ -n "$owner" ]; then chown -h -- "$owner" "$1"; fi
}
"#;

/// Makes the directory `$1` of a `WORKDIR`, after [`MAKE_DIR`]. Runs as root;
/// as in Docker, the owner is the `USER` in force.
const WORKDIR_SCRIPT: &str = r#"make_dir "$1""#;

/// Puts the files of a `COPY` in place, after [`MAKE_DIR`]: `$1` their tar,
/// `$2` the destination, `$3` the mode (or empty), `$4` the name of the one
/// file that may land at the destination itself (else empty), `$5` not empty
/// when a directory was copied. Runs as root.
///
/// The owner and mode are for what is copied. They are set on the unpacked
/// files before those are put in place, so a directory that is there already
/// keeps its own, at any depth, and so does all else in it. Directories made
/// on the way to the destination get the owner. A link at the path of a copied
/// file is replaced, not written through; a link to a directory (`/bin`) stays
/// and is copied into.
const COPY_SCRIPT: &str = r#"
tar="$1"; dest="$2"; mode="$3"; name="$4"; dir="$5"
tmp=$(mktemp -d /tmp/.cua-copy.XXXXXX)
trap 'rm -rf "$tmp" "$tar"' EXIT
new="$tmp/new"
mkdir "$new"
tar -xpof "$tar" -C "$new"
rm -f "$tar"
if [ -n "$owner" ]; then chown -R -- "$owner" "$new"; fi
if [ -n "$mode" ]; then find "$new" -mindepth 1 -exec chmod -- "$mode" {} +; fi
place() {
  if [ -d "$1" ] && [ -d "$2" ]; then
    for f in "$1"/* "$1"/.[!.]* "$1"/..?*; do
      if [ -e "$f" ]; then place "$f" "${2%/}/${f##*/}"; fi
    done
  elif [ -d "$2" ]; then
    echo "COPY: $2 is a directory" >&2; exit 1
  elif [ -d "$1" ] && { [ -e "$2" ] || [ -L "$2" ]; }; then
    echo "COPY: $2 is not a directory" >&2; exit 1
  else
    mv -f -- "$1" "$2"
  fi
}
if [ -d "$dest" ]; then
  place "$new" "$dest"
elif [ -n "$name" ]; then
  make_dir "$(dirname -- "$dest")"
  place "$new/$name" "$dest"
else
  make_dir "$dest"
  place "$new" "$dest"
  if [ -n "$dir" ] && [ -n "$mode" ]; then chmod -- "$mode" "$dest"; fi
fi
"#;

/// `c` with its variables expanded and its destination absolute.
fn resolved(
    c: &dockerfile::Copy,
    scope: &BTreeMap<String, String>,
    workdir: &str,
) -> dockerfile::Copy {
    let expand = |v: &String| dockerfile::expand(v, scope);
    let mut dest = expand(&c.dest);
    if !dest.starts_with('/') {
        dest = format!("{}/{dest}", workdir.trim_end_matches('/'));
    }
    dockerfile::Copy {
        add: c.add,
        from: c.from.clone(),
        chown: c.chown.as_ref().map(expand),
        chmod: c.chmod.as_ref().map(expand),
        sources: c.sources.iter().map(expand).collect(),
        dest,
    }
}

/// Whether what is copied goes into the destination, never to its very path.
fn into_dir(c: &dockerfile::Copy) -> bool {
    c.sources.len() > 1 || matches!(c.dest.rsplit('/').next(), Some("" | "." | ".."))
}

/// A path for the files of a `COPY` in the build Space, until they are placed.
fn staging_path() -> String {
    format!("/tmp/.cua-copy-{:016x}.tar", rand::random::<u64>())
}

/// A file to copy: its path below the destination, its SHA-256 and its mode.
type CopyFile = (String, String, u32);

/// A Space an image layer is being built in.
pub struct BuildSpace {
    /// Hermetic tests over mock Spaces: commands are logged, not run.
    dry_run: bool,
    m: Arc<Modal>,
    who: crate::backend::Identity,
    pub name: String,
    pub client: SpacesdClient,
    driver: String,
}

impl BuildSpace {
    /// Runs `argv` as `user` in `cwd`, streaming output to `log`; `Err`
    /// carries the exit code (or the reason).
    pub async fn run(
        &self,
        argv: &[String],
        env: &BTreeMap<String, String>,
        cwd: &str,
        user: &str,
        log: &Arc<BuildLog>,
    ) -> Result<(), String> {
        if self.dry_run {
            log.push(format!("(dry run) {}", argv.join(" ")));
            return Ok(());
        }
        let Some((program, args)) = argv.split_first() else {
            return Err("there is no command to run".into());
        };
        let (program, args, u, cwd) = crate::guest::as_user_in(
            &self.driver,
            user,
            program.clone(),
            args.to_vec(),
            cwd.to_string(),
        );
        let mut cmd = Command::new(program).args(args);
        for (k, v) in env {
            cmd = cmd.env(k, v);
        }
        if !u.is_empty() {
            cmd = cmd.user(u);
        }
        if !cwd.is_empty() {
            cmd = cmd.cwd(cwd);
        }
        let mut h = self.client.spawn(cmd).await.map_err(|e| e.to_string())?;
        let (mut stdout, mut stderr) = (LineSplitter::default(), LineSplitter::default());
        loop {
            match h.next_event().await.map_err(|e| e.to_string())? {
                Some(ProcessEvent::Stdout { data, .. } | ProcessEvent::Pty { data, .. }) => {
                    log_lines(log, stdout.push(&data));
                }
                Some(ProcessEvent::Stderr { data, .. }) => log_lines(log, stderr.push(&data)),
                Some(ProcessEvent::Exit(st)) => {
                    log_lines(log, stdout.end().into_iter().chain(stderr.end()));
                    return match (st.code, st.error) {
                        (Some(0), _) => Ok(()),
                        (Some(c), _) => Err(c.to_string()),
                        (None, Some(e)) => Err(e),
                        (None, None) => Err(format!("killed by {:?}", st.signal)),
                    };
                }
                None => return Err("the build process vanished".into()),
            }
        }
    }

    /// Runs `script` as root, after [`MAKE_DIR`] for `owner`.
    async fn run_owned<const N: usize>(
        &self,
        script: &str,
        owner: &str,
        args: [&str; N],
        log: &Arc<BuildLog>,
    ) -> Result<(), String> {
        let script = format!("{MAKE_DIR}{script}");
        let mut argv = ["/bin/sh", "-c", &script, "sh", owner]
            .map(String::from)
            .to_vec();
        argv.extend(args.map(String::from));
        self.run(&argv, &BTreeMap::new(), "/", "root", log).await
    }

    /// Makes the directory of a `WORKDIR`, for `user` (empty: root).
    async fn make_workdir(&self, dir: &str, user: &str, log: &Arc<BuildLog>) -> Result<(), String> {
        self.run_owned(WORKDIR_SCRIPT, user, [dir], log)
            .await
            .map_err(|code| format!("WORKDIR {dir} failed ({code})\n{}", log.tail()))
    }

    /// Puts the files in `tar`, a path in the Space, where the [`resolved`]
    /// `c` says, with its owner and mode. See [`COPY_SCRIPT`] for `name`.
    async fn place(
        &self,
        tar: &str,
        c: &dockerfile::Copy,
        name: &str,
        copies_dir: bool,
        log: &Arc<BuildLog>,
    ) -> Result<(), String> {
        let dest = &c.dest;
        let owner = c.chown.as_deref().unwrap_or_default();
        let mode = c.chmod.as_deref().unwrap_or_default();
        let dir = if copies_dir { "dir" } else { "" };
        self.run_owned(COPY_SCRIPT, owner, [tar, dest, mode, name, dir], log)
            .await
            .map_err(|code| format!("COPY to {dest} failed ({code})\n{}", log.tail()))
    }

    pub async fn checkpoint_as(&self, cp: &str) -> Result<(), String> {
        // A leftover from an earlier, interrupted build of the same layer.
        let _ = self.m.backend.delete_checkpoint(&self.who, cp).await;
        self.m
            .checkpoint_retry(&self.who, &self.name, cp)
            .await
            .map_err(|e| format!("could not save the layer: {e}"))
    }

    pub async fn discard(&self) {
        let _ = self.m.backend.delete(&self.who, &self.name).await;
        self.m.live.drivers.forget(&self.name).await;
    }

    pub fn driver(&self) -> &str {
        &self.driver
    }
}

impl Modal {
    /// `Image.run_function`: runs the Function in a container made from the
    /// parent layer and takes the container's disk as the layer. The Function
    /// is the one the client registered (`is_builder_function`); the input is
    /// the arguments `run_function` was given.
    async fn build_with_function(
        self: &Arc<Self>,
        rec: &ImageRec,
        spec: &Spec,
        log: &Arc<BuildLog>,
    ) -> Result<Built, String> {
        use crate::modal::pb::api as pb;
        let parent_id = spec
            .base_images
            .first()
            .map(|(_, id)| id.clone())
            .ok_or("a build function needs the image it runs on")?;
        let parent = self.ensure_image(parent_id).await?;
        let f = self
            .function(&spec.build_function_id)
            .filter(|f| f.key_id == rec.key_id && f.created)
            .ok_or_else(|| {
                format!(
                    "the build function {} was not created",
                    spec.build_function_id
                )
            })?;
        let def = self.function_def(&f);
        let caller = self
            .caller_of_key(&rec.key_id)
            .await
            .ok_or("the key of this image is gone")?;
        log.push(format!(
            "Running the build function {} in a container",
            def.function_name
        ));
        let input = if spec.build_function_input.is_empty() {
            pb::FunctionInput {
                args_oneof: Some(pb::function_input::ArgsOneof::Args(
                    NO_ARGS_PICKLE.to_vec().into(),
                )),
                data_format: pb::DataFormat::Pickle as i32,
                ..Default::default()
            }
        } else {
            use base64::Engine;
            use prost::Message;
            let raw = base64::engine::general_purpose::STANDARD
                .decode(&spec.build_function_input)
                .map_err(|e| format!("the build function's arguments: {e}"))?;
            pb::FunctionInput::decode(raw.as_slice())
                .map_err(|e| format!("the build function's arguments: {e}"))?
        };
        let call = self.new_call(&caller, &f, 0);
        self.add_inputs(
            &caller,
            &f.id,
            &call,
            &[pb::FunctionPutInputsItem {
                idx: 0,
                input: Some(input),
                ..Default::default()
            }],
        )
        .map_err(|e| e.message().to_string())?;
        let wait =
            std::time::Duration::from_secs(u64::from(def.timeout_secs).clamp(60, 3600) + 300);
        let out = self
            .wait_outputs(&caller, &call, None, "", 1, wait, false)
            .await
            .map_err(|e| e.message().to_string())?;
        let item = out
            .outputs
            .into_iter()
            .next()
            .ok_or("the build function did not finish in time")?;
        let result = item.result.unwrap_or_default();
        if result.status != 1 {
            let why = if result.exception.is_empty() {
                "it failed".to_string()
            } else {
                result.exception
            };
            self.stop_build_container(&f.id, &item.task_id);
            return Err(format!(
                "the build function {} failed: {why}",
                def.function_name
            ));
        }
        // The container that ran it holds the layer's disk.
        let space = {
            let g = self.fns.lock().expect("fns");
            g.queues
                .get(&f.id)
                .and_then(|q| q.containers.get(&item.task_id))
                .and_then(|c| c.space.clone())
        };
        let mut built = (*parent).clone();
        if let Some((who, name)) = space {
            let cp = format!("modal-{}", &rec.hash[..20.min(rec.hash.len())]);
            let _ = self.backend.delete_checkpoint(&who, &cp).await;
            // The runtime's own files are not part of the layer.
            if let Ok(client) = self.backend.spacesd(&who, &name).await {
                let driver = self.live.drivers.of(&name, &client).await;
                let _ =
                    crate::guest::run_as(&client, &driver, "root", "rm -rf /__modal", &[]).await;
            }
            self.checkpoint_retry(&who, &name, &cp)
                .await
                .map_err(|e| format!("could not save the layer: {e}"))?;
            built.checkpoint = Some(cp);
            built.image = None;
            built.reboot = false;
        } else {
            log.push("(test runtime: no Space to snapshot; the layer is its parent)".to_string());
        }
        self.stop_build_container(&f.id, &item.task_id);
        log.push("Build function finished");
        Ok(built)
    }

    /// Ends the one-use container of a build function.
    fn stop_build_container(&self, function_id: &str, task_id: &str) {
        {
            let mut g = self.fns.lock().expect("fns");
            if let Some(c) = g
                .queues
                .get_mut(function_id)
                .and_then(|q| q.containers.get_mut(task_id))
            {
                c.stop = true;
            }
        }
        self.fn_changed();
    }

    /// The caller (key entry) behind a key id.
    pub async fn caller_of_key(&self, key_id: &str) -> Option<crate::modal::Caller> {
        self.keys
            .read()
            .await
            .keys
            .iter()
            .find(|k| k.id() == key_id)
            .cloned()
            .map(|k| crate::modal::Caller(k, false))
    }

    /// `COPY --from=ghcr.io/astral-sh/uv:<tag> /uv <dest>`: how Modal's
    /// `uv_pip_install` and `uv_sync` put `uv` in an image. The image holds
    /// only the binary, so the same release's, checked against its pinned
    /// SHA-256, is copied as a context file is. A release without a pin and any
    /// other `--from` source are refused.
    async fn copy_from_uv(
        &self,
        sp: &BuildSpace,
        from: &str,
        c: &dockerfile::Copy,
        log: &Arc<BuildLog>,
    ) -> Result<(), String> {
        let (repo, tag) = from.split_once(':').unwrap_or((from, "latest"));
        let srcs: Vec<&str> = c.sources.iter().map(String::as_str).collect();
        if repo != "ghcr.io/astral-sh/uv" || !matches!(srcs.as_slice(), ["/uv"] | ["/uvx"]) {
            return Err(format!(
                "COPY --from={from} needs a multi-stage build; only the uv binary (`COPY --from=ghcr.io/astral-sh/uv:<tag> /uv <dest>`, what uv_pip_install writes) is supported in image layers"
            ));
        }
        let bin = &srcs[0][1..];
        let staged = staging_path();
        let dir = format!("{staged}.d");
        let fetch =
            pinned::copy_uv(tag, bin, &format!("{dir}/{bin}")).map_err(|e| e.to_string())?;
        let script = format!(
            "set -e\numask 077\nmkdir {dir}\ntrap 'rm -rf {dir}' EXIT\n{fetch}\ntar -cf {staged} -C {dir} {bin}"
        );
        sp.run(
            &["/bin/sh".into(), "-c".into(), script],
            &BTreeMap::new(),
            "/",
            "root",
            log,
        )
        .await
        .map_err(|code| format!("COPY --from={from} failed ({code})\n{}", log.tail()))?;
        let name = if into_dir(c) { "" } else { bin };
        sp.place(&staged, c, name, false, log).await
    }

    /// The tar of `files`, for [`COPY_SCRIPT`]. Blocking.
    fn pack(&self, files: &[CopyFile]) -> Result<tempfile::TempPath, String> {
        let io = |e: std::io::Error| format!("packing the files to copy: {e}");
        let (file, path) = tempfile::NamedTempFile::new().map_err(io)?.into_parts();
        let mut tar = tar::Builder::new(std::io::BufWriter::new(file));
        for (rel, sha, mode) in files {
            let data = self
                .blobs
                .get_sha(sha)
                .ok_or_else(|| format!("context file {rel} is missing from the gateway's store"))?;
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(*mode);
            h.set_mtime(now_s() as u64);
            tar.append_data(&mut h, rel, data.as_slice()).map_err(io)?;
        }
        let file = tar.into_inner().map_err(io)?;
        file.into_inner().map_err(|e| io(e.into_error()))?;
        Ok(path)
    }

    /// `COPY` / `ADD` of context files and mount files into the build Space.
    #[allow(clippy::too_many_arguments)]
    async fn copy_into(
        self: &Arc<Self>,
        sp: &BuildSpace,
        spec: &Spec,
        c: &dockerfile::Copy,
        envs: &BTreeMap<String, String>,
        args: &BTreeMap<String, String>,
        workdir: &str,
        log: &Arc<BuildLog>,
    ) -> Result<(), String> {
        let c = &resolved(c, &scope(envs, args), workdir);
        if let Some(from) = &c.from {
            return self.copy_from_uv(sp, from, c, log).await;
        }
        // `add_python`: `COPY /python/. /usr/local` from Modal's global
        // python-build-standalone mount, which holds no files here. The same
        // Python version is installed with uv (into /usr/local/bin).
        if let Some(v) = self
            .db
            .read(|d| d.mounts.get(&spec.context_mount_id).cloned())
            .and_then(|m| m.name)
            .and_then(|n| standalone_python_version(&n))
            && c.sources.iter().all(|s| {
                s.trim_end_matches('/') == "/python/." || s == "/python/" || s == "/python"
            })
        {
            log.push(format!("Installing Python {v} (python-build-standalone)"));
            return sp
                .run(
                    &["/bin/sh".into(), "-c".into(), python_script(&v)],
                    &BTreeMap::new(),
                    "/",
                    "root",
                    log,
                )
                .await;
        }
        // The files available: the layer's context files, then the mount's.
        let mut files: Vec<(String, String, Option<u32>)> = spec
            .context_files
            .iter()
            .map(|f| {
                (
                    f.filename.trim_start_matches('/').to_string(),
                    f.sha256.clone(),
                    None,
                )
            })
            .collect();
        if let Some(m) = self
            .db
            .read(|d| d.mounts.get(&spec.context_mount_id).cloned())
        {
            files.extend(m.files.iter().map(|f| {
                (
                    f.filename.trim_start_matches('/').to_string(),
                    f.sha256.clone(),
                    f.mode,
                )
            }));
        }
        let mut copied: Vec<CopyFile> = Vec::new();
        let (mut file_name, mut copies_dir) = (String::new(), false);
        for src in &c.sources {
            let pat = src
                .trim_start_matches("./")
                .trim_start_matches('/')
                .to_string();
            let pat = if pat.is_empty() || pat == "." {
                String::new()
            } else {
                pat
            };
            let glob = globset::Glob::new(&pat)
                .map_err(|e| format!("bad COPY source {src:?}: {e}"))?
                .compile_matcher();
            let mut hits: Vec<&(String, String, Option<u32>)> = Vec::new();
            for f in &files {
                let under = pat.is_empty()
                    || f.0 == pat
                    || f.0.starts_with(&format!("{}/", pat.trim_end_matches('/')));
                if under || glob.is_match(&f.0) {
                    hits.push(f);
                }
            }
            if hits.is_empty() {
                return Err(format!(
                    "COPY failed: no source files were specified or found for {src:?}"
                ));
            }
            // A directory (or a glob matching several files) copies its
            // contents into `dest`; a single file lands at `dest`.
            let single_file = hits.len() == 1 && hits[0].0 == pat;
            for (name, sha, mode) in hits {
                let rel = if single_file {
                    name.rsplit('/').next().unwrap_or(name)
                } else {
                    let dir = pat.trim_end_matches('/');
                    let below = name.strip_prefix(dir);
                    copies_dir |= below.is_some();
                    below.map_or(name.as_str(), |r| r.trim_start_matches('/'))
                };
                if rel.split('/').any(|part| part == "..") {
                    return Err(format!("COPY source {name:?} leaves the build context"));
                }
                if single_file && !into_dir(c) {
                    file_name = rel.to_string();
                }
                copied.push((rel.to_string(), sha.clone(), mode.unwrap_or(0o644) & 0o7777));
            }
        }
        let n = copied.len();
        let m = self.clone();
        let tar = tokio::task::spawn_blocking(move || m.pack(&copied))
            .await
            .map_err(|e| e.to_string())??;
        let staged = staging_path();
        sp.client
            .upload(
                &staged,
                &*tar,
                cua_spacesd_client::UploadOptions {
                    permissions: 0o600,
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| format!("COPY to {} failed: {e}", c.dest))?;
        sp.place(&staged, c, &file_name, copies_dir, log).await?;
        log.push(format!("Copied {n} file(s)"));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// A build that prints without end does not fill the gateway's memory,
    /// also with empty lines, and its error still shows how it ended.
    #[test]
    fn a_build_log_is_bounded_and_keeps_its_end() {
        for line in ["x".repeat(cua_spaces::lines::MAX_LINE), String::new()] {
            let log = BuildLog::new();
            let cost = line.len() + size_of::<String>();
            let n = MAX_LOG / cost;
            for _ in 0..2 * n {
                log.push(line.clone());
            }
            log.push("Build failed: the end");
            let kept = log.lines_from(0);
            assert_eq!(kept.len(), n + 1);
            assert!(kept[n].contains("not kept"), "{}", kept[n]);
            // A reader goes on from where it was.
            assert_eq!(log.lines_from(n), kept[n..]);
            assert!(log.lines_from(n + 1).is_empty());
            let tail = log.tail();
            assert!(tail.ends_with("Build failed: the end"));
            assert_eq!(tail.split('\n').count(), TAIL_LINES);
        }
    }

    /// A build's output is read in chunks that end anywhere, also inside a
    /// character, and its two streams do not run into each other.
    #[tokio::test]
    async fn a_character_split_between_chunks_stays_whole_in_the_build_log() {
        let mock = Arc::new(crate::backend::mock::MockBackend::new());
        let (m, _dir) = Modal::for_tests(mock.clone()).unwrap();
        let sp = m
            .open_build_space("k", "im-1", Source::Image(None))
            .await
            .unwrap();
        let state = mock.state(&sp.name).await.unwrap();
        state
            .output_chunk
            .store(1, std::sync::atomic::Ordering::SeqCst);
        *state.script_handler.lock().unwrap() = Some(Arc::new(|_, line| {
            let out = "caf\u{e9}\r\n\n\u{65e5}\u{672c}".into();
            (line == "build").then(|| (0, out, "\u{1f600} done".into()))
        }));
        let log = BuildLog::new();
        let argv = ["/bin/sh", "-c", "build"].map(String::from);
        sp.run(&argv, &BTreeMap::new(), "", sp.driver(), &log)
            .await
            .unwrap();
        assert_eq!(
            log.lines_from(0),
            ["caf\u{e9}", "", "\u{65e5}\u{672c}", "\u{1f600} done"]
        );
    }

    #[test]
    fn tools_come_from_pinned_releases() {
        let py = python_script("3.12");
        assert!(py.contains(&pinned::install_uv("")));
        for (tag, version) in [
            ("latest", "2.9.0-0"),
            ("2.1.1-debian12-slim", "2.1.1-0"),
            ("1.5.10-bookworm-slim", "1.5.10-0"),
        ] {
            let s = micromamba_script(&python_version(tag)).unwrap();
            assert!(
                s.contains(&format!("/download/{version}/micromamba-")),
                "{s}"
            );
            assert!(s.contains("micromamba activate \"${ENV_NAME:-base}\""));
        }
        let e = micromamba_script("9.9.9").unwrap_err();
        assert!(e.contains("no pinned SHA-256"), "{e}");
    }

    /// Builds the image `id`, of these lines on the image `base`.
    async fn layer(m: &Arc<Modal>, id: &str, base: Option<&str>, lines: &[&str]) -> Arc<Built> {
        let rec = ImageRec {
            id: id.into(),
            key_id: "k".into(),
            created_at: 0.0,
            spec: Spec {
                base_images: base
                    .map(|b| ("base".into(), b.into()))
                    .into_iter()
                    .collect(),
                commands: lines.iter().map(|c| c.to_string()).collect(),
                ..Default::default()
            },
            hash: hex::encode(sha2::Sha256::digest(id)),
            status: Status::Pending,
            built: None,
            tags: Default::default(),
            expires_at: None,
        };
        m.db.write(|d| d.images.insert(rec.id.clone(), rec));
        m.ensure_image(id.into()).await.unwrap()
    }

    /// `Image.env` and `Image.workdir` send their values in single quotes
    /// (Python's `shlex.quote`): they arrive as the program gave them. The
    /// other forms of a value mean what they mean to Docker.
    #[tokio::test]
    async fn quoted_values_reach_the_image_as_they_were_given() {
        let mock = Arc::new(crate::backend::mock::MockBackend::new());
        let (mut m, _dir) = Modal::for_tests(mock).unwrap();
        Arc::get_mut(&mut m).unwrap().cfg.dry_run_builds = true;
        let commands = [
            "FROM ghcr.io/trycua/linux:24.04",
            "ENV BASE=/srv",
            "ENV PASSWORD='pa$word'",
            "ENV HASH='$2b$12$BASE'",
            "ENV PATTERN='^\\d+\\$BASE'",
            "ENV ESCAPED=\\$BASE",
            "ENV QUOTED=\"$BASE/bin\"",
            "ENV NESTED=${NONE:-${BASE}/x}",
            "ARG ROOT=${BASE}/app",
            "ENV APP=$ROOT",
            "WORKDIR '/my app'",
            "USER \"app\"",
        ];
        let built = layer(&m, "im-1", None, &commands).await;
        let want = [
            ("BASE", "/srv"),
            ("PASSWORD", "pa$word"),
            ("HASH", "$2b$12$BASE"),
            ("PATTERN", "^\\d+\\$BASE"),
            ("ESCAPED", "$BASE"),
            ("QUOTED", "/srv/bin"),
            ("NESTED", "/srv/x"),
            ("APP", "/srv/app"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()));
        assert_eq!(built.env, BTreeMap::from(want));
        assert_eq!(built.workdir.as_deref(), Some("/my app"));
        assert_eq!(built.user.as_deref(), Some("app"));
    }

    /// `Image.workdir` is a layer with nothing but a `WORKDIR`: its directory
    /// is made all the same, for the `USER` of the layers below.
    #[tokio::test]
    async fn a_layer_of_only_a_workdir_makes_the_directory() {
        let mock = Arc::new(crate::backend::mock::MockBackend::new());
        let (mut m, _dir) = Modal::for_tests(mock).unwrap();
        Arc::get_mut(&mut m).unwrap().cfg.dry_run_builds = true;
        let user = layer(
            &m,
            "im-user",
            None,
            &["FROM ghcr.io/trycua/linux:24.04", "USER app"],
        );
        assert_eq!(user.await.checkpoint, None);
        let lines = ["FROM base", "WORKDIR /srv", "WORKDIR app"];
        let built = layer(&m, "im-dir", Some("im-user"), &lines).await;
        assert!(built.checkpoint.is_some());
        assert_eq!(built.workdir.as_deref(), Some("/srv/app"));
        let log = m.build_log("im-dir").await.lines_from(0);
        for dir in ["/srv", "/srv/app"] {
            let end = format!("{WORKDIR_SCRIPT} sh app {dir}");
            assert!(log.iter().any(|l| l.ends_with(&end)), "{dir}: {log:?}");
        }

        let built = layer(&m, "im-none", None, &["FROM scratch", "WORKDIR /srv"]).await;
        assert_eq!(built.checkpoint, None);
        assert_eq!(built.workdir.as_deref(), Some("/srv"));
    }

    #[test]
    fn standalone_mount_names() {
        assert_eq!(
            standalone_python_version("python-build-standalone.20230826.3.11.5-gnu").as_deref(),
            Some("3.11.5")
        );
        assert_eq!(
            standalone_python_version("python-build-standalone.20241008.3.13.0t-gnu").as_deref(),
            Some("3.13.0t")
        );
        assert_eq!(standalone_python_version("modal-client-mount-1.6.2"), None);
    }

    #[test]
    fn maps_bases() {
        let m = HashMap::from([("nvcr.io/x:1".to_string(), "my-image".to_string())]);
        assert_eq!(
            classify_base("python:3.12-slim-bookworm", &m),
            Ok(Base::Python("3.12".into()))
        );
        assert_eq!(
            classify_base("python:3.11.9", &m),
            Ok(Base::Python("3.11.9".into()))
        );
        assert_eq!(
            classify_base("python:slim", &m),
            Ok(Base::Python("3".into()))
        );
        assert_eq!(
            classify_base("docker.io/library/python:3.10", &m),
            Ok(Base::Python("3.10".into()))
        );
        assert_eq!(classify_base("ubuntu:22.04", &m), Ok(Base::Distro));
        assert_eq!(classify_base("debian:bookworm", &m), Ok(Base::Distro));
        assert_eq!(
            classify_base("ghcr.io/trycua/linux:24.04", &m),
            Ok(Base::Cua("ghcr.io/trycua/linux:24.04".into()))
        );
        assert_eq!(
            classify_base("nvcr.io/x:1", &m),
            Ok(Base::Cua("my-image".into()))
        );
        assert_eq!(classify_base("scratch", &m), Ok(Base::Scratch));
        let e = classify_base("nvcr.io/nvidia/pytorch:22.12-py3", &m).unwrap_err();
        assert!(e.contains("cua-spacesd"), "{e}");
    }

    #[test]
    fn python_versions_parse() {
        assert_eq!(python_version("3.12.7-slim-bookworm"), "3.12.7");
        assert_eq!(python_version("3.13t"), "3.13");
        assert_eq!(python_version("latest"), "3");
    }

    #[test]
    fn hashes_depend_on_everything_that_changes_the_image() {
        let s = Spec {
            commands: vec!["FROM base".into(), "RUN a".into()],
            ..Default::default()
        };
        let a = spec_hash(&s, &["p1".into()], &[]);
        assert_eq!(a, spec_hash(&s, &["p1".into()], &[]));
        assert_ne!(a, spec_hash(&s, &["p2".into()], &[]));
        let mut t = s.clone();
        t.commands.push("RUN b".into());
        assert_ne!(a, spec_hash(&t, &["p1".into()], &[]));
        t = s.clone();
        t.build_args.insert("X".into(), "1".into());
        assert_ne!(a, spec_hash(&t, &["p1".into()], &[]));
        assert_ne!(a, spec_hash(&s, &["p1".into()], &["secret:x".into()]));
    }
}

/// `COPY` and `WORKDIR` in an image: a directory of this computer stands in for the
/// build Space, where what the build uploads is written and what it runs is
/// run.
#[cfg(all(test, unix))]
mod copy_tests {
    use super::*;
    use crate::modal::db::{MountFileRec, MountRec};
    use std::collections::HashSet;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::{Path, PathBuf};
    use std::process::Command;

    /// An image with an `etc` that has files in it, and a build context.
    struct Image {
        root: Arc<tempfile::TempDir>,
        context: Vec<(&'static str, u32)>,
    }

    /// Writes what was uploaded since the last time, as cua-spacesd does: a
    /// link at the path of a file is replaced.
    fn write_uploads(files: Vec<(String, Vec<u8>)>, done: &Mutex<HashSet<String>>, root: &Path) {
        for (p, data) in files {
            let path = PathBuf::from(&p);
            assert!(path.starts_with(root) || p.starts_with("/tmp/.cua-"), "{p}");
            if done.lock().unwrap().insert(p) {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                let _ = std::fs::remove_file(&path);
                std::fs::write(&path, data).unwrap();
            }
        }
    }

    impl Image {
        fn new() -> Self {
            let image = Self {
                root: Arc::new(tempfile::tempdir().unwrap()),
                context: vec![
                    ("app.conf", 0o640),
                    ("conf/.hidden", 0o640),
                    ("conf/sub/new", 0o750),
                ],
            };
            for d in ["bin", "image/etc/sub"] {
                std::fs::create_dir_all(image.path(d)).unwrap();
            }
            for f in ["etc/shadow", "etc/sub/key"] {
                std::fs::write(image.at(f), "secret").unwrap();
                image.set_mode(f, 0o600);
            }
            image.set_mode("etc", 0o711);
            image.set_mode("etc/sub", 0o710);
            // Only root may run the real one: this writes down the owner and
            // the path it is given, and knows no user `nobody-here`.
            let chown = "#!/bin/sh\n\
                case \"$*\" in *nobody-here*) echo 'invalid user' >&2; exit 1;; esac\n\
                for a; do case \"$a\" in -*) ;; *) break;; esac; done\n\
                for path; do :; done\n\
                echo \"$a $path\" >> \"$CHOWN_LOG\"\n";
            std::fs::write(image.path("bin/chown"), chown).unwrap();
            std::fs::set_permissions(image.path("bin/chown"), PermissionsExt::from_mode(0o755))
                .unwrap();
            image
        }

        fn path(&self, p: &str) -> PathBuf {
            self.root.path().join(p)
        }

        /// A path of the image.
        fn at(&self, p: &str) -> PathBuf {
            self.path("image").join(p)
        }

        fn mode(&self, p: &str) -> u32 {
            let m = std::fs::metadata(self.at(p)).unwrap_or_else(|e| panic!("{p}: {e}"));
            m.permissions().mode() & 0o7777
        }

        fn set_mode(&self, p: &str, mode: u32) {
            std::fs::set_permissions(self.at(p), PermissionsExt::from_mode(mode)).unwrap();
        }

        fn read(&self, p: &str) -> String {
            std::fs::read_to_string(self.at(p)).unwrap_or_else(|e| panic!("{p}: {e}"))
        }

        /// What a `COPY --from=ghcr.io/astral-sh/uv` needs: a `curl` that gives
        /// a release whose digest is the pinned one.
        fn with_uv() -> Self {
            let image = Self::new();
            let target = "uv-x86_64-unknown-linux-musl";
            std::fs::create_dir(image.path(target)).unwrap();
            for bin in ["uv", "uvx"] {
                std::fs::write(image.path(target).join(bin), bin).unwrap();
            }
            let tar = Command::new("tar")
                .arg("-czf")
                .arg(image.path("uv.tgz"))
                .arg("-C")
                .arg(image.root.path())
                .arg(target)
                .status();
            assert!(tar.unwrap().success());
            let script = pinned::copy_uv("latest", "uv", "/x").unwrap();
            let (_, sha) = script.split_once("sha256=").unwrap();
            let sha = sha.split_whitespace().next().unwrap();
            let curl = format!(
                "while [ \"$1\" != -o ]; do shift; done; cp '{}' \"$2\"",
                image.path("uv.tgz").display()
            );
            for (name, body) in [
                ("curl", curl),
                ("sha256sum", format!("echo {sha}")),
                (
                    "uname",
                    "if [ \"$1\" = -s ]; then echo Linux; else echo x86_64; fi".into(),
                ),
            ] {
                let path = image.path("bin").join(name);
                std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
                std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
            }
            image
        }

        /// Builds a `COPY`, for which the `USER` does not matter.
        async fn copy(&self, line: &str) -> Result<Vec<String>, String> {
            self.build(line, "").await
        }

        /// Builds `line`, in which `@` is the image's root, as `USER user`, and
        /// gives what it changed the owner of, as `owner path`.
        async fn build(&self, line: &str, user: &str) -> Result<Vec<String>, String> {
            let mock = Arc::new(crate::backend::mock::MockBackend::new());
            let (m, _dir) = Modal::for_tests(mock.clone()).unwrap();
            let files = self.context.iter().map(|(name, mode)| MountFileRec {
                filename: name.to_string(),
                sha256: m.blobs.put_sha(None, name.as_bytes()).unwrap(),
                size: name.len() as u64,
                mode: Some(*mode),
            });
            let mount = MountRec {
                id: "mo-1".into(),
                key_id: "k".into(),
                name: None,
                created_at: 0.0,
                files: files.collect(),
            };
            m.db.write(|d| d.mounts.insert("mo-1".into(), mount));
            let spec = Spec {
                context_mount_id: "mo-1".into(),
                ..Default::default()
            };
            let sp = m
                .open_build_space("k", "im-1", Source::Image(None))
                .await
                .unwrap();
            let state = mock.state(&sp.name).await.unwrap();
            let before = state.started_processes().len();
            let (root, log) = (self.root.clone(), self.path("chown.log"));
            let done = Arc::new(Mutex::new(HashSet::new()));
            let seen = done.clone();
            *state.script_handler.lock().unwrap() = Some(Arc::new(move |state, _| {
                write_uploads(state.files(), &seen, root.path());
                let run = state.started_processes().pop()?.config?;
                assert_eq!(run.user, "root");
                let out = Command::new(&run.command)
                    .args(&run.args)
                    .env(
                        "PATH",
                        format!("{}:/usr/bin:/bin", root.path().join("bin").display()),
                    )
                    .env("CHOWN_LOG", root.path().join("chown.log"))
                    .output()
                    .unwrap();
                Some((out.status.code()?, out.stdout, out.stderr))
            }));
            let _ = std::fs::remove_file(&log);
            let image = self.path("image").display().to_string();
            let text = format!("FROM x\n{}", line.replace('@', &image));
            let instrs = dockerfile::parse(&text).unwrap();
            let envs = [("UID".to_string(), "1000".to_string())].into();
            let build_log = BuildLog::new();
            let none = BTreeMap::new();
            let (r, runs) = match &instrs[1] {
                Instr::Copy(c) => (
                    m.copy_into(&sp, &spec, c, &envs, &none, &image, &build_log)
                        .await,
                    1 + usize::from(c.from.is_some()),
                ),
                Instr::Workdir(w) => {
                    let dir = dockerfile::expand(w, &envs);
                    (sp.make_workdir(&dir, user, &build_log).await, 1)
                }
                _ => panic!("{line}"),
            };
            write_uploads(state.files(), &done, self.root.path());
            assert!(state.started_processes().len() <= before + runs, "{line}");
            for p in done.lock().unwrap().iter() {
                assert!(!p.starts_with("/tmp/.cua-") || !Path::new(p).exists());
            }
            r?;
            Ok(std::fs::read_to_string(&log)
                .unwrap_or_default()
                .lines()
                .map(|l| match l.split_once(&format!("{image}/")) {
                    Some((owner, path)) => format!("{owner}{path}"),
                    None => format!("{} (staged)", l.rsplit_once(' ').unwrap().0),
                })
                .collect())
        }

        /// What was in the image is as it was.
        fn assert_untouched(&self, case: &str) {
            for (p, mode) in [
                ("etc", 0o711),
                ("etc/shadow", 0o600),
                ("etc/sub", 0o710),
                ("etc/sub/key", 0o600),
            ] {
                assert_eq!(self.mode(p), mode, "{case}: {p}");
            }
            for p in ["etc/shadow", "etc/sub/key"] {
                assert_eq!(self.read(p), "secret", "{case}: {p}");
            }
        }
    }

    /// `COPY --chown=app app.conf /etc/` is about `app.conf`: the directory it
    /// lands in and the files beside it keep their owner and mode.
    #[tokio::test]
    async fn owner_and_mode_are_set_on_what_is_copied_alone() {
        for dest in ["@/etc/", "@/etc", "@/etc/app.conf", "etc/"] {
            let image = Image::new();
            let owned = image
                .copy(&format!("COPY --chown=app:app --chmod=644 app.conf {dest}"))
                .await
                .unwrap();
            assert_eq!(owned, ["app:app (staged)"], "{dest}");
            assert_eq!(image.mode("etc/app.conf"), 0o644, "{dest}");
            assert_eq!(image.read("etc/app.conf"), "app.conf", "{dest}");
            image.assert_untouched(dest);
        }
        // `COPY --chmod=755 entrypoint.sh /`, and a mode the client sent.
        let image = Image::new();
        image.copy("COPY --chmod=755 app.conf @/").await.unwrap();
        assert_eq!(image.mode("app.conf"), 0o755);
        image.copy("COPY app.conf @/plain").await.unwrap();
        assert_eq!(image.mode("plain"), 0o640);
        image.assert_untouched("/");
    }

    #[tokio::test]
    async fn a_copied_directory_leaves_the_ones_it_goes_into_alone() {
        for (flags, modes) in [("--chmod=755", [0o755, 0o755]), ("", [0o640, 0o750])] {
            let image = Image::new();
            let owned = image
                .copy(&format!("COPY --chown=app:app {flags} conf @/etc"))
                .await
                .unwrap();
            assert_eq!(owned, ["app:app (staged)"], "{flags}");
            assert_eq!(image.mode("etc/.hidden"), modes[0], "{flags}");
            assert_eq!(image.mode("etc/sub/new"), modes[1], "{flags}");
            image.assert_untouched(flags);
        }
    }

    /// As in Docker, a directory made for the copy is the new owner's too; the
    /// mode is for what is copied.
    #[tokio::test]
    async fn directories_made_for_a_copy_get_its_owner() {
        let image = Image::new();
        let owned = image
            .copy("COPY --chown=a:b --chmod=600 app.conf @/etc/x/y/")
            .await
            .unwrap();
        assert_eq!(owned, ["a:b (staged)", "a:b etc/x", "a:b etc/x/y/"]);
        assert_eq!(image.mode("etc/x/y/app.conf"), 0o600);
        assert_eq!(image.mode("etc/x/y"), 0o755);

        let owned = image
            .copy("COPY --chown=a:b --chmod=750 conf @/srv/app")
            .await
            .unwrap();
        assert_eq!(owned, ["a:b (staged)", "a:b srv", "a:b srv/app"]);
        assert_eq!(image.mode("srv"), 0o755);
        for p in ["srv/app", "srv/app/sub", "srv/app/sub/new"] {
            assert_eq!(image.mode(p), 0o750, "{p}");
        }

        image.copy("COPY app.conf conf @/opt/all").await.unwrap();
        assert_eq!(image.read("opt/all/app.conf"), "app.conf");
        assert_eq!(image.read("opt/all/sub/new"), "conf/sub/new");
        image.assert_untouched("made directories");
    }

    /// A link at the path of a copied file is replaced; one to a directory, as
    /// `/bin` is, stays and is copied into.
    #[tokio::test]
    async fn links_in_the_image() {
        for dest in ["@/srv/", "@/srv/app.conf"] {
            let image = Image::new();
            std::fs::create_dir(image.at("srv")).unwrap();
            symlink(image.at("etc/shadow"), image.at("srv/app.conf")).unwrap();
            image
                .copy(&format!("COPY --chown=app:app --chmod=644 app.conf {dest}"))
                .await
                .unwrap();
            assert!(!image.at("srv/app.conf").is_symlink(), "{dest}");
            assert_eq!(image.read("srv/app.conf"), "app.conf", "{dest}");
            image.assert_untouched(dest);
        }

        let mut image = Image::new();
        image.context = vec![("root/bin/tool", 0o755), ("bin", 0o644)];
        std::fs::create_dir_all(image.at("usr/bin")).unwrap();
        symlink("usr/bin", image.at("bin")).unwrap();
        image.set_mode("usr/bin", 0o711);
        for line in [
            "COPY --chown=a:b root @/",
            "COPY --chown=a:b root/bin @/bin",
        ] {
            let owned = image.copy(line).await.unwrap();
            assert_eq!(owned, ["a:b (staged)"], "{line}");
            assert_eq!(image.read("usr/bin/tool"), "root/bin/tool", "{line}");
            std::fs::remove_file(image.at("usr/bin/tool")).unwrap();
        }
        // A file does not take the place of a directory.
        let e = image.copy("COPY bin @/").await.unwrap_err();
        assert!(e.contains("is a directory"), "{e}");
        assert_eq!(
            std::fs::read_link(image.at("bin")).unwrap(),
            Path::new("usr/bin")
        );
        assert_eq!(image.mode("usr/bin"), 0o711);
    }

    #[tokio::test]
    async fn a_source_does_not_leave_the_context() {
        for name in ["../etc/shadow", "conf/../../etc/shadow"] {
            let mut image = Image::new();
            image.context = vec![(name, 0o644)];
            let e = image.copy("COPY . @/srv/").await.unwrap_err();
            assert!(e.contains("leaves the build context"), "{e}");
            image.assert_untouched(name);
        }
    }

    #[tokio::test]
    async fn owners_are_read_as_docker_reads_them() {
        let image = Image::new();
        for (flag, owner) in [
            ("app", "app:"),
            ("$UID", "1000:1000"),
            ("1:2", "1:2"),
            (":staff", ":staff"),
            ("a;false", "a;false:"),
        ] {
            let line = format!("COPY --chown={flag} app.conf @/etc/");
            let owned = image.copy(&line).await.unwrap();
            assert_eq!(owned, [format!("{owner} (staged)")], "{flag}");
        }
        let owned = image
            .copy("COPY --chown=$UNSET app.conf @/etc/")
            .await
            .unwrap();
        assert!(owned.is_empty(), "{owned:?}");

        // An owner that could not be set fails the build and copies nothing.
        let e = image
            .copy("COPY --chown=nobody-here app.conf @/new/")
            .await
            .unwrap_err();
        assert!(e.contains("invalid user"), "{e}");
        assert!(!image.at("new").exists());
    }

    /// `USER app`, `WORKDIR /etc` does not make `/etc` the property of `app`.
    #[tokio::test]
    async fn a_workdir_that_is_there_keeps_its_owner() {
        let image = Image::new();
        symlink("etc", image.at("conf")).unwrap();
        for dir in ["", "/", "/etc", "/etc/", "/etc/sub", "/etc/sub/..", "/conf"] {
            let owned = image
                .build(&format!("WORKDIR @{dir}"), "app")
                .await
                .unwrap();
            assert!(owned.is_empty(), "WORKDIR {dir}: {owned:?}");
        }
        for dir in ["/", "/tmp", "/etc"] {
            let owned = image.build(&format!("WORKDIR {dir}"), "app").await.unwrap();
            assert!(owned.is_empty(), "WORKDIR {dir}: {owned:?}");
        }
        image.assert_untouched("WORKDIR");
    }

    /// Every directory made for a `WORKDIR` is the build user's, and none above
    /// them is, also where the way there is through a link.
    #[tokio::test]
    async fn directories_made_for_a_workdir_are_the_build_users() {
        let image = Image::new();
        symlink("etc", image.at("conf")).unwrap();
        for (dir, user, made) in [
            ("etc/a/b", "app", vec!["app: etc/a", "app: etc/a/b"]),
            ("etc/a/b", "other", vec![]),
            ("etc/a/c", "1000", vec!["1000:1000 etc/a/c"]),
            ("etc/a/d", "app:staff", vec!["app:staff etc/a/d"]),
            ("etc/a/root", "", vec![]),
            ("conf/linked", "app", vec!["app: conf/linked"]),
            ("etc/x/../y", "app", vec!["app: etc/x", "app: etc/x/../y"]),
            // Nothing in a path or a user is for the shell to run.
            (
                "a b/$(id) \"*\"",
                "u;false",
                vec!["u;false: a b", "u;false: a b/$(id) \"*\""],
            ),
        ] {
            let owned = image.build(&format!("WORKDIR '@/{dir}'"), user).await;
            assert_eq!(owned.unwrap(), made, "{dir}");
            assert!(image.at(dir).is_dir(), "{dir}");
        }
        let owned = image.build("WORKDIR \"@/it's\"", "app").await.unwrap();
        assert_eq!(owned, ["app: it's"]);
        assert_eq!(image.mode("etc/a"), 0o755);
        assert!(image.at("etc/linked").is_dir());
        image.assert_untouched("made directories");
    }

    /// A file in the way, or a user there is not, fails the build.
    #[tokio::test]
    async fn a_workdir_that_cannot_be_made_fails_the_build() {
        let image = Image::new();
        for (dir, user) in [
            ("etc/shadow", "app"),
            ("etc/shadow/sub", "app"),
            ("srv", "nobody-here"),
        ] {
            let e = image
                .build(&format!("WORKDIR @/{dir}"), user)
                .await
                .unwrap_err();
            assert!(e.starts_with("WORKDIR /") && e.contains(dir), "{e}");
        }
        image.assert_untouched("failed");
    }

    /// `uv` from its image is copied as a context file is: with the owner and
    /// mode asked for, which are not for the directories that are there.
    #[tokio::test]
    async fn uv_is_copied_with_its_owner_and_mode() {
        let from = "--from=ghcr.io/astral-sh/uv:latest";
        for (line, at, mode, owned) in [
            ("/uv @/etc/uv", "etc/uv", 0o755, vec![]),
            (
                "--chown=app:app --chmod=700 /uv @/etc/",
                "etc/uv",
                0o700,
                vec!["app:app (staged)"],
            ),
            // A directory without a `/`, a relative path and a variable.
            (
                "--chown=$UID /uvx @/etc",
                "etc/uvx",
                0o755,
                vec!["1000:1000 (staged)"],
            ),
            (
                "--chown=app /uv tools/uv",
                "tools/uv",
                0o755,
                vec!["app: (staged)", "app: tools"],
            ),
            (
                "--chmod=500 /uv \"@/it's $UID\"",
                "it's 1000",
                0o500,
                vec![],
            ),
        ] {
            let image = Image::with_uv();
            let got = image.copy(&format!("COPY {from} {line}")).await.unwrap();
            assert_eq!(got, owned, "{line}");
            assert_eq!(image.mode(at), mode, "{line}");
            assert_eq!(
                image.read(at),
                if line.contains("uvx") { "uvx" } else { "uv" }
            );
            image.assert_untouched(line);
        }

        // A link at the destination is replaced, not written through.
        let image = Image::with_uv();
        symlink(image.at("etc/shadow"), image.at("uv")).unwrap();
        image
            .copy(&format!("COPY {from} --chown=app --chmod=755 /uv @/uv"))
            .await
            .unwrap();
        assert!(!image.at("uv").is_symlink());
        image.assert_untouched("link");

        let e = image
            .copy(&format!("COPY {from} --chown=nobody-here /uv @/new/uv"))
            .await
            .unwrap_err();
        assert!(e.contains("invalid user"), "{e}");
        assert!(!image.at("new").exists());
    }
}
