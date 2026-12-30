// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Sealed delivery to a pinned machine key (S1).
//!
//! Keyvault site-login passwords and teleport session bundles cross
//! `relay:` Spaces through `relay.cua.ai`, which terminates TLS and parses
//! every request: without this, it sees those secrets in the clear. This
//! crate seals such a payload end to end, from the sender to the one
//! machine (cua-spacesd) whose public key it was sealed to, so a relay (or
//! anyone else) in the path forwards only ciphertext.
//!
//! Construction (no hand-rolled crypto; every primitive is a vetted
//! RustCrypto / dalek crate): an ephemeral X25519 keypair per delivery,
//! Diffie-Hellman with the recipient's long-term public key, HKDF-SHA256 to
//! derive a one-time symmetric key bound to both public keys, and
//! XChaCha20Poly1305 (a 24-byte random nonce, safe against birthday-bound
//! collisions without a counter) over the plaintext, authenticating the
//! delivery's identity and freshness as associated data: the machine
//! (Space) id, a purpose string (so a Keyvault delivery cannot be replayed
//! as a teleport one or vice versa) and a timestamp. [`ReplayGuard`] rejects
//! a re-sent envelope and a stale one. A key exchange that a low-order point
//! would force to a known secret is refused ([`Error::WeakKey`]).
//!
//! The answer to a delivery can be sealed too ([`seal_for_reply`],
//! [`open_for_reply`]): a [`ReplyKey`] comes from the same key exchange under
//! its own HKDF salt and info, so only the sender of that one envelope can
//! open the answer and only the machine it was sealed to can have made it.
//!
//! This is the sealing primitive and the machine keypair / pinning
//! plumbing; wiring it into a specific delivery path (Keyvault site-login,
//! teleport `ImportSession`) is done where that path already lives (see
//! `cua_teleport::send`, `cua_spaces_ext::daemon`, and the matching
//! `cua-spacesd-server` receiver). [`PinStore`] mirrors the pattern
//! `cua_relay::client::AccountLink` already uses to pin the relay's own
//! key: trust-on-first-use, refuse on any later mismatch.

use std::collections::HashMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use hkdf::Hkdf;
use rand_core::{OsRng, TryRngCore as _};
use sha2::Sha256;
use x25519_dalek::{PublicKey, StaticSecret};
/// Wiping secrets from memory, for the callers of [`open`].
pub use zeroize;
use zeroize::{Zeroize, Zeroizing};

/// Envelope format version.
pub const VERSION: u8 = 1;
/// How stale a `created_at` may be before [`open`] refuses it outright,
/// independent of [`ReplayGuard`].
pub const MAX_AGE_SECS: u64 = 300;
/// Longest plaintext this crate will seal or open in memory: a Keyvault
/// password, or a whole teleport session bundle (cookies, small config
/// files -- typically well under a megabyte; this is generous headroom,
/// not a target size). Both `cua_teleport::upload_bundle` and the guest's
/// unseal read the whole payload into memory to seal or open it (this is a
/// single-shot AEAD, not a streaming one), so a bundle over this bound is
/// refused on a `relay:` Space, never sent unsealed; wire a streaming construction instead of raising
/// this further if that stops being rare.
pub const MAX_PLAINTEXT_LEN: usize = 64 * 1024 * 1024;

/// Errors sealing or opening an envelope.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    /// `open` on ciphertext that does not decrypt: a tampered envelope, or
    /// the wrong recipient key.
    #[error("the envelope does not decrypt: tampered, or sealed to a different computer key")]
    Tampered,
    /// `space_id` or `purpose` did not match what the envelope was sealed
    /// under (still fails decryption above; this is for callers that check
    /// the AAD before even attempting to decrypt).
    #[error("envelope is for {0:?}, not this delivery")]
    WrongContext(&'static str),
    /// `created_at` is more than [`MAX_AGE_SECS`] in the past or future.
    #[error("envelope is stale or its clock is off")]
    Stale,
    /// The same (space, purpose, nonce) was already opened.
    #[error("envelope already delivered (replay)")]
    Replay,
    /// The replay guard holds as many live envelopes as it may, so whether
    /// this one was already opened could not be remembered.
    #[error("too many sealed envelopes in a short time; try again in a few minutes")]
    ReplayGuardFull,
    /// A public key of low order: the shared secret would be the same known
    /// value for everyone.
    #[error("the X25519 public key is of low order and protects nothing")]
    WeakKey,
    /// Another key or guest id than the one pinned.
    #[error(
        "{0} is already pinned to a different key or guest; unpin it first if this is an intentional re-key"
    )]
    PinMismatch(String),
    /// The plaintext or a field exceeded a bound.
    #[error("{0}")]
    TooLarge(&'static str),
    /// Malformed bytes (not one of this crate's envelopes).
    #[error("malformed sealed envelope: {0}")]
    Malformed(&'static str),
    /// Local storage (keypair or pin file) failed.
    #[error("{0}")]
    Storage(String),
}

/// A machine's long-term X25519 public key, pinned by the sender. Never one
/// of low order: every way to make one checks.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct MachinePublicKey([u8; 32]);

impl MachinePublicKey {
    /// The key a machine reported.
    pub fn from_bytes(key: [u8; 32]) -> Result<Self, Error> {
        // A clamped scalar is a multiple of the cofactor, so it takes exactly
        // the low-order points (in any encoding) to the identity.
        agree(&StaticSecret::from([1; 32]), &key)?;
        Ok(Self(key))
    }

    /// The 32 bytes of the key.
    pub fn to_bytes(self) -> [u8; 32] {
        self.0
    }

    /// Base64url (no padding), for display and config.
    pub fn to_base64url(self) -> String {
        b64().encode(self.0)
    }

    /// Parses a base64url-encoded 32-byte key.
    pub fn from_base64url(s: &str) -> Result<Self, Error> {
        let raw = b64()
            .decode(s.trim())
            .map_err(|_| Error::Malformed("public key is not base64url"))?;
        let arr: [u8; 32] = raw
            .try_into()
            .map_err(|_| Error::Malformed("public key must be 32 bytes"))?;
        Self::from_bytes(arr)
    }
}

/// The Diffie-Hellman secret with `peer`, refusing a low-order one.
fn agree(secret: &StaticSecret, peer: &[u8; 32]) -> Result<x25519_dalek::SharedSecret, Error> {
    let shared = secret.diffie_hellman(&PublicKey::from(*peer));
    if !shared.was_contributory() {
        return Err(Error::WeakKey);
    }
    Ok(shared)
}

/// Who a guest is, for the `space_id` of an envelope sealed to it: a digest
/// of its key and of `os_identity`, what its operating system calls this
/// installation (`/etc/machine-id`, a platform UUID; empty when it has none).
/// A guest works this out from its own state and never from an envelope, so a
/// copy of the key on another machine does not open what was sealed to the
/// first one. The OS identity itself is not revealed.
pub fn guest_id(key: MachinePublicKey, os_identity: &str) -> String {
    use sha2::Digest as _;
    let mut hasher = Sha256::new();
    hasher.update(b"cua-machine-seal/guest-id/v1\0");
    hasher.update(key.0);
    hasher.update(os_identity.as_bytes());
    b64().encode(hasher.finalize())
}

/// Whether `id` is shaped like a [`guest_id`]. One arrives over the network
/// and is stored in the pin file.
pub fn is_guest_id(id: &str) -> bool {
    id.len() == 43
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn b64() -> base64_lite::Base64Url {
    base64_lite::Base64Url
}

/// Minimal base64url (no padding) so this crate does not need the `base64`
/// dependency just for key display.
mod base64_lite {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

    pub struct Base64Url;

    impl Base64Url {
        pub fn encode(&self, bytes: impl AsRef<[u8]>) -> String {
            let bytes = bytes.as_ref();
            let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
            for chunk in bytes.chunks(3) {
                let b0 = chunk[0];
                let b1 = *chunk.get(1).unwrap_or(&0);
                let b2 = *chunk.get(2).unwrap_or(&0);
                let n = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
                out.push(ALPHABET[(n >> 18) as usize & 0x3f] as char);
                out.push(ALPHABET[(n >> 12) as usize & 0x3f] as char);
                if chunk.len() > 1 {
                    out.push(ALPHABET[(n >> 6) as usize & 0x3f] as char);
                }
                if chunk.len() > 2 {
                    out.push(ALPHABET[n as usize & 0x3f] as char);
                }
            }
            out
        }

        pub fn decode(&self, s: &str) -> Result<Vec<u8>, ()> {
            let mut out = Vec::with_capacity(s.len() * 3 / 4);
            let mut buf = 0u32;
            let mut bits = 0u32;
            for c in s.bytes() {
                let v = match c {
                    b'A'..=b'Z' => c - b'A',
                    b'a'..=b'z' => c - b'a' + 26,
                    b'0'..=b'9' => c - b'0' + 52,
                    b'-' => 62,
                    b'_' => 63,
                    _ => return Err(()),
                };
                buf = (buf << 6) | u32::from(v);
                bits += 6;
                if bits >= 8 {
                    bits -= 8;
                    out.push((buf >> bits) as u8);
                }
            }
            Ok(out)
        }
    }
}

/// A machine's long-term X25519 keypair. The guest (cua-spacesd) generates
/// one at first start and keeps it in its own state, 0600; a sender never
/// holds more than the [`MachinePublicKey`] it pinned.
pub struct MachineKeypair {
    secret: StaticSecret,
    public: MachinePublicKey,
}

impl MachineKeypair {
    /// A fresh random keypair.
    pub fn generate() -> Self {
        let mut bytes = [0u8; 32];
        OsRng.try_fill_bytes(&mut bytes).expect("OS RNG");
        let secret = StaticSecret::from(bytes);
        bytes.zeroize();
        let public = MachinePublicKey(PublicKey::from(&secret).to_bytes());
        Self { secret, public }
    }

    /// A fresh random keypair whose secret also depends on `extra`: the
    /// SHA-256 of the OS randomness and `extra`. A guest restored from a
    /// memory snapshot may share its kernel's random state with every other
    /// clone until the kernel reseeds; mixing in bytes the caller drew from
    /// its own CSPRNG (`InitRequest.entropy`) keeps two clones' keys apart
    /// even then.
    pub fn generate_mixed(extra: &[u8]) -> Self {
        use sha2::Digest as _;
        let mut os = [0u8; 32];
        OsRng.try_fill_bytes(&mut os).expect("OS RNG");
        let mut hasher = sha2::Sha256::new();
        hasher.update(b"cua-machine-seal/keygen/v1\0");
        hasher.update(os);
        hasher.update((extra.len() as u64).to_be_bytes());
        hasher.update(extra);
        let mut bytes: [u8; 32] = hasher.finalize().into();
        os.zeroize();
        let secret = StaticSecret::from(bytes);
        bytes.zeroize();
        let public = MachinePublicKey(PublicKey::from(&secret).to_bytes());
        Self { secret, public }
    }

    /// Replaces the keypair at `path` with a new one
    /// ([`Self::generate_mixed`] over `extra`), saved 0600. The old key no
    /// longer opens anything sealed to this machine afterwards.
    pub fn regenerate(path: &Path, extra: &[u8]) -> Result<Self, Error> {
        let _lock = lock_beside(path)?;
        let keypair = Self::generate_mixed(extra);
        keypair.save(path)?;
        Ok(keypair)
    }

    /// This machine's public key, to be pinned by a sender.
    pub fn public(&self) -> MachinePublicKey {
        self.public
    }

    /// Loads the keypair at `path`, generating and saving one (0600) on
    /// first use, so a restart keeps the same key senders have pinned. Of
    /// several first uses at once, one makes the key and the others load it.
    pub fn load_or_create(path: &Path) -> Result<Self, Error> {
        if let Some(keypair) = Self::load(path)? {
            return Ok(keypair);
        }
        let _lock = lock_beside(path)?;
        if let Some(keypair) = Self::load(path)? {
            return Ok(keypair);
        }
        let keypair = Self::generate();
        keypair.save(path)?;
        Ok(keypair)
    }

    /// The keypair at `path`; `None` when there is no such file. A symlink or
    /// anything but a regular file is refused, and a key other users could
    /// read is made private again.
    fn load(path: &Path) -> Result<Option<Self>, Error> {
        use std::io::Read as _;
        let Some(file) = open_regular(path)? else {
            return Ok(None);
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = file.metadata().map_err(|e| storage(path, e))?.permissions();
            if mode.mode() & 0o077 != 0 {
                file.set_permissions(std::fs::Permissions::from_mode(0o600))
                    .map_err(|e| storage(path, e))?;
            }
        }
        // Room for one byte too many, and never reallocated: no copy of the
        // key is left behind.
        let mut raw = Zeroizing::new(Vec::with_capacity(64));
        file.take(33)
            .read_to_end(&mut raw)
            .map_err(|e| storage(path, e))?;
        let bytes: Zeroizing<[u8; 32]> = Zeroizing::new(
            raw.as_slice()
                .try_into()
                .map_err(|_| storage(path, "not 32 bytes"))?,
        );
        let secret = StaticSecret::from(*bytes);
        let public = MachinePublicKey(PublicKey::from(&secret).to_bytes());
        Ok(Some(Self { secret, public }))
    }

    fn save(&self, path: &Path) -> Result<(), Error> {
        write_private(path, self.secret.as_bytes())
    }
}

/// Writes `bytes` to `path` atomically at mode 0600, making its directory
/// ([`cua_home::write_private`]). Refuses (loudly) a write under the user's
/// real `~/.cua` from a test process that forgot to isolate `CUA_HOME`.
fn write_private(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    cua_home::guard_write(path)
        .and_then(|()| cua_home::write_private(path, bytes))
        .map_err(|e| storage(path, e))
}

fn storage(path: &Path, why: impl std::fmt::Display) -> Error {
    Error::Storage(format!("{}: {why}", path.display()))
}

/// What a sender pinned for a machine: its key and, where the delivery is
/// bound to one, its [`guest_id`] (else empty).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Pin {
    key: MachinePublicKey,
    guest_id: String,
}

/// A sender's TOFU pin store: `machine id -> public key`. Mirrors
/// `cua_relay::client::AccountLink`'s pinning of the relay's own key: the
/// first key seen for an id is trusted and persisted; any later key
/// reported for the same id is refused rather than silently replacing the
/// pin (a re-pin needs an explicit, out-of-band confirmation this crate
/// does not itself provide -- see `unpin`).
pub struct PinStore {
    path: Option<std::path::PathBuf>,
    pins: std::sync::Mutex<HashMap<String, Pin>>,
}

impl PinStore {
    /// An in-memory store.
    pub fn in_memory() -> Self {
        Self {
            path: None,
            pins: std::sync::Mutex::default(),
        }
    }

    /// Loads (or starts) the store persisted at `path`. Only a file that
    /// does not exist is an empty store: a symlink, anything but a regular
    /// file, and a file with no pin in it are refused.
    pub fn open(path: std::path::PathBuf) -> Result<Self, Error> {
        let pins = load_pins(&path)?;
        Ok(Self {
            path: Some(path),
            pins: std::sync::Mutex::new(pins),
        })
    }

    /// Applies `change` to the pins and saves them when it returns `true`.
    /// For a persisted store this runs under a lock file and on what the
    /// file holds then, so senders pinning at the same time (other processes
    /// included) keep each other's pins. A failed save changes nothing.
    fn update(
        &self,
        change: impl FnOnce(&mut HashMap<String, Pin>) -> Result<bool, Error>,
    ) -> Result<(), Error> {
        let mut pins = self.pins.lock().expect("pins");
        let Some(path) = &self.path else {
            change(&mut pins)?;
            return Ok(());
        };
        let mut lock = lock_beside(path)?;
        let saved = load_pins(path)?;
        let emptied = is_emptied(&mut lock).map_err(|e| storage(path, e))?;
        if saved.is_empty() && !pins.is_empty() && !emptied {
            return Err(storage(path, "it was removed while in use"));
        }
        if emptied && !saved.is_empty() {
            // Pinned again since by a sender that does not keep the note.
            note_emptied(&mut lock, false).map_err(|e| storage(path, e))?;
        }
        *pins = saved;
        let mut next = pins.clone();
        if change(&mut next)? {
            if next.is_empty() {
                note_emptied(&mut lock, true).map_err(|e| storage(path, e))?;
            }
            save_pins(path, &next)?;
            if !next.is_empty() {
                note_emptied(&mut lock, false).map_err(|e| storage(path, e))?;
            }
            *pins = next;
        }
        Ok(())
    }

    /// The pinned key for `machine_id`, if any.
    pub fn get(&self, machine_id: &str) -> Option<MachinePublicKey> {
        self.pins
            .lock()
            .expect("pins")
            .get(machine_id)
            .map(|pin| pin.key)
    }

    /// Pins `key` for `machine_id`: trust-on-first-use. A different key for
    /// an id already pinned is refused ([`Error::PinMismatch`], the existing
    /// pin unchanged); the same key again is a harmless no-op.
    pub fn pin(&self, machine_id: &str, key: MachinePublicKey) -> Result<(), Error> {
        self.pin_new(machine_id, key, "")
    }

    /// [`Self::pin`], with the [`guest_id`] that holds the key: another guest
    /// with the same key is refused too.
    pub fn pin_guest(
        &self,
        machine_id: &str,
        key: MachinePublicKey,
        guest_id: &str,
    ) -> Result<(), Error> {
        if !is_guest_id(guest_id) {
            return Err(Error::Malformed("not a guest id"));
        }
        self.pin_new(machine_id, key, guest_id)
    }

    fn pin_new(
        &self,
        machine_id: &str,
        key: MachinePublicKey,
        guest_id: &str,
    ) -> Result<(), Error> {
        // The file has one pin a line, its fields separated by a space.
        if machine_id.is_empty() || machine_id.contains(char::is_whitespace) {
            return Err(Error::Malformed("not a machine id"));
        }
        let pin = Pin {
            key,
            guest_id: guest_id.to_owned(),
        };
        // A pin that was not saved is not one: a retry must not pass on it.
        self.update(|pins| match pins.get(machine_id) {
            Some(existing) if *existing == pin => Ok(false),
            Some(_) => Err(Error::PinMismatch(machine_id.to_owned())),
            None => {
                pins.insert(machine_id.to_owned(), pin);
                Ok(true)
            }
        })
    }

    /// Removes a pin (an intentional re-key, or a machine that is gone).
    pub fn unpin(&self, machine_id: &str) -> Result<(), Error> {
        self.update(|pins| Ok(pins.remove(machine_id).is_some()))
    }

    /// Whether `machine_id` has a pinned key.
    pub fn is_pinned(&self, machine_id: &str) -> bool {
        self.pins.lock().expect("pins").contains_key(machine_id)
    }
}

/// An exclusive advisory lock on the key or pin store at `path`, held across
/// a read-modify-write. It is a file of its own beside the store, which each
/// save replaces, and is never removed: a waiter could then hold a lock on a
/// file nobody else sees.
fn lock_beside(path: &Path) -> Result<std::fs::File, Error> {
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(".lock");
    let lock = path.with_file_name(name);
    let open = || {
        cua_home::guard_write(&lock)?;
        if let Some(dir) = lock.parent().filter(|d| !d.as_os_str().is_empty()) {
            cua_home::create_private_dirs(dir)?;
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).truncate(false).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let file = cua_home::open_no_follow(&lock, &mut opts)?;
        if !file.metadata()?.is_file() {
            return Err(std::io::Error::other("it is not a regular file"));
        }
        file.lock()?;
        Ok(file)
    };
    open().map_err(|e: std::io::Error| storage(&lock, e))
}

/// What the pin store's lock file holds while the store has no file because
/// its last pin was removed ([`PinStore::unpin`]). Without it a store that
/// other senders still have pins of was taken away from under them.
const EMPTIED: &[u8] = b"emptied";

/// Whether the held `lock` says the pin store was emptied by a sender.
fn is_emptied(lock: &mut std::fs::File) -> std::io::Result<bool> {
    use std::io::{Read as _, Seek as _};
    let mut note = Vec::new();
    lock.rewind()?;
    lock.take(EMPTIED.len() as u64 + 1).read_to_end(&mut note)?;
    Ok(note == EMPTIED)
}

/// Writes or clears the note [`is_emptied`] reads.
fn note_emptied(lock: &mut std::fs::File, emptied: bool) -> std::io::Result<()> {
    use std::io::{Seek as _, Write as _};
    lock.set_len(0)?;
    if emptied {
        lock.rewind()?;
        lock.write_all(EMPTIED)?;
        lock.sync_all()?;
    }
    Ok(())
}

/// Opens the regular file at `path` for reading; `None` when there is no such
/// file. The checks are on the opened file, so it cannot be swapped between
/// check and read.
fn open_regular(path: &Path) -> Result<Option<std::fs::File>, Error> {
    let file = match cua_home::open_no_follow(path, std::fs::OpenOptions::new().read(true)) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            // Only to say why: the open already refused it.
            let link = std::fs::symlink_metadata(path).is_ok_and(|m| m.is_symlink());
            return Err(if link {
                storage(path, "it is a symlink")
            } else {
                storage(path, e)
            });
        }
    };
    let meta = file.metadata().map_err(|e| storage(path, e))?;
    if meta.is_symlink() {
        return Err(storage(path, "it is a symlink"));
    }
    if !meta.is_file() {
        return Err(storage(path, "it is not a regular file"));
    }
    Ok(Some(file))
}

/// Reads the pins at `path`; none when there is no such file.
fn load_pins(path: &Path) -> Result<HashMap<String, Pin>, Error> {
    use std::io::Read as _;
    let Some(mut file) = open_regular(path)? else {
        return Ok(HashMap::new());
    };
    let mut raw = Vec::new();
    file.read_to_end(&mut raw).map_err(|e| storage(path, e))?;
    let pins = parse_pins(&raw).map_err(|e| match e {
        Error::WeakKey => e,
        e => storage(path, e),
    })?;
    // A store is only ever saved with a pin in it: this one lost them.
    if pins.is_empty() {
        return Err(storage(path, "it is empty"));
    }
    Ok(pins)
}

/// Replaces the pins at `path`; with none left the file goes, as an empty
/// one is refused by [`load_pins`].
fn save_pins(path: &Path, pins: &HashMap<String, Pin>) -> Result<(), Error> {
    if pins.is_empty() {
        return cua_home::guard_write(path)
            .and_then(|()| std::fs::remove_file(path))
            .map_err(|e| storage(path, e));
    }
    let mut lines: Vec<String> = pins
        .iter()
        .map(|(id, pin)| {
            let line = format!("{id} {} {}", pin.key.to_base64url(), pin.guest_id);
            line.trim_end().to_owned()
        })
        .collect();
    lines.sort();
    write_private(path, lines.join("\n").as_bytes())
}

fn parse_pins(raw: &[u8]) -> Result<HashMap<String, Pin>, Error> {
    let text =
        std::str::from_utf8(raw).map_err(|_| Error::Storage("pin file is not UTF-8".into()))?;
    let mut pins = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut fields = line.split_whitespace();
        let (Some(id), Some(key), guest_id, None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return Err(Error::Storage("malformed pin line".into()));
        };
        let pin = Pin {
            key: MachinePublicKey::from_base64url(key)?,
            guest_id: guest_id.unwrap_or_default().to_owned(),
        };
        if pins
            .insert(id.to_owned(), pin.clone())
            .is_some_and(|p| p != pin)
        {
            return Err(Error::Storage(format!(
                "{id} has two different keys or guests"
            )));
        }
    }
    Ok(pins)
}

/// A sealed payload: only this struct's bytes ([`SealedEnvelope::to_bytes`])
/// are meant to cross an untrusted relay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SealedEnvelope {
    sender_pub: [u8; 32],
    nonce: [u8; 24],
    space_id: String,
    purpose: String,
    created_at: u64,
    ciphertext: Vec<u8>,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Associated data binding an envelope to its delivery: the fields a
/// tampered envelope cannot change without the AEAD tag failing, but which
/// this crate leaves visible (a relay may legitimately need the machine id
/// to route; nothing here is a secret).
fn aad(space_id: &str, purpose: &str, created_at: u64, sender_pub: &[u8; 32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + 2 + space_id.len() + 2 + purpose.len() + 8 + 32);
    out.push(VERSION);
    out.extend_from_slice(&(space_id.len() as u16).to_be_bytes());
    out.extend_from_slice(space_id.as_bytes());
    out.extend_from_slice(&(purpose.len() as u16).to_be_bytes());
    out.extend_from_slice(purpose.as_bytes());
    out.extend_from_slice(&created_at.to_be_bytes());
    out.extend_from_slice(sender_pub);
    out
}

/// HKDF salt of the key an envelope is sealed with.
const REQUEST_SALT: &[u8] = b"cua-machine-seal/v1";
/// HKDF salt of the key its answer is sealed with.
const REPLY_SALT: &[u8] = b"cua-machine-seal/v1/reply";

fn derive_key(
    shared: &x25519_dalek::SharedSecret,
    salt: &[u8],
    info: &[&[u8]],
) -> Zeroizing<[u8; 32]> {
    let hk = Hkdf::<Sha256>::new(Some(salt), shared.as_bytes());
    let mut okm = Zeroizing::new([0u8; 32]);
    hk.expand_multi_info(info, okm.as_mut())
        .expect("32-byte okm");
    okm
}

fn cipher(key: &[u8; 32]) -> XChaCha20Poly1305 {
    XChaCha20Poly1305::new(&Key::from(*key))
}

/// The key one answer is sealed with: both ends of a delivery have it, and
/// nobody else. Used up by its one use.
pub struct ReplyKey {
    key: Zeroizing<[u8; 32]>,
    /// The delivery being answered.
    aad: Vec<u8>,
}

impl ReplyKey {
    fn new(
        shared: &x25519_dalek::SharedSecret,
        recipient_pub: &[u8; 32],
        sender_pub: &[u8; 32],
        nonce: &[u8; 24],
        request_aad: &[u8],
    ) -> Self {
        Self {
            key: derive_key(shared, REPLY_SALT, &[sender_pub, recipient_pub, nonce]),
            aad: [b"reply".as_slice(), request_aad, nonce].concat(),
        }
    }

    /// Seals the answer: a random nonce, then the ciphertext.
    pub fn seal(self, plaintext: &[u8]) -> Result<Vec<u8>, Error> {
        if plaintext.len() > MAX_PLAINTEXT_LEN {
            return Err(Error::TooLarge("plaintext"));
        }
        let mut nonce = [0u8; 24];
        OsRng.try_fill_bytes(&mut nonce).expect("OS RNG");
        let payload = Payload {
            msg: plaintext,
            aad: &self.aad,
        };
        let sealed = cipher(&self.key)
            .encrypt(&XNonce::from(nonce), payload)
            .map_err(|_| Error::Tampered)?;
        Ok([nonce.as_slice(), &sealed].concat())
    }

    /// Opens the answer to the envelope this key came with.
    pub fn open(self, sealed: &[u8]) -> Result<Zeroizing<Vec<u8>>, Error> {
        let (nonce, ciphertext) = sealed
            .split_first_chunk::<24>()
            .ok_or(Error::Malformed("truncated"))?;
        // The plaintext and its 16-byte tag.
        if ciphertext.len() > MAX_PLAINTEXT_LEN + 16 {
            return Err(Error::TooLarge("ciphertext"));
        }
        let payload = Payload {
            msg: ciphertext,
            aad: &self.aad,
        };
        cipher(&self.key)
            .decrypt(&XNonce::from(*nonce), payload)
            .map(Zeroizing::new)
            .map_err(|_| Error::Tampered)
    }
}

/// Seals `plaintext` to `recipient`, bound to `space_id` and `purpose`
/// (both become associated data the AEAD tag covers, so an envelope for one
/// Space or purpose cannot be replayed as another). A fresh ephemeral
/// keypair is generated for this call alone.
pub fn seal(
    recipient: MachinePublicKey,
    space_id: &str,
    purpose: &str,
    plaintext: &[u8],
) -> Result<SealedEnvelope, Error> {
    seal_for_reply(recipient, space_id, purpose, plaintext).map(|(envelope, _)| envelope)
}

/// [`seal`], with the key that opens the answer.
pub fn seal_for_reply(
    recipient: MachinePublicKey,
    space_id: &str,
    purpose: &str,
    plaintext: &[u8],
) -> Result<(SealedEnvelope, ReplyKey), Error> {
    if plaintext.len() > MAX_PLAINTEXT_LEN {
        return Err(Error::TooLarge("plaintext"));
    }
    if space_id.len() > u16::MAX as usize || purpose.len() > u16::MAX as usize {
        return Err(Error::TooLarge("space_id or purpose"));
    }
    let mut eph_bytes = [0u8; 32];
    OsRng.try_fill_bytes(&mut eph_bytes).expect("OS RNG");
    let ephemeral = StaticSecret::from(eph_bytes);
    eph_bytes.zeroize();
    let sender_pub = PublicKey::from(&ephemeral).to_bytes();
    let shared = agree(&ephemeral, &recipient.0)?;
    let key = derive_key(&shared, REQUEST_SALT, &[&sender_pub, &recipient.0]);

    let mut nonce = [0u8; 24];
    OsRng.try_fill_bytes(&mut nonce).expect("OS RNG");
    let created_at = now_secs();
    let ad = aad(space_id, purpose, created_at, &sender_pub);
    let ciphertext = cipher(&key)
        .encrypt(
            &XNonce::from(nonce),
            Payload {
                msg: plaintext,
                aad: &ad,
            },
        )
        .map_err(|_| Error::Tampered)?;
    let reply = ReplyKey::new(&shared, &recipient.0, &sender_pub, &nonce, &ad);
    let envelope = SealedEnvelope {
        sender_pub,
        nonce,
        space_id: space_id.to_owned(),
        purpose: purpose.to_owned(),
        created_at,
        ciphertext,
    };
    Ok((envelope, reply))
}

/// Opens `envelope` with `recipient`'s secret key, checking it is for
/// `expected_space_id` / `expected_purpose` and not stale
/// ([`MAX_AGE_SECS`]) or a replay ([`ReplayGuard`]) before decrypting.
/// `expected_space_id` must be something the caller knows by itself: passing
/// the envelope's own back checks nothing.
pub fn open(
    recipient: &MachineKeypair,
    expected_space_id: &str,
    expected_purpose: &str,
    replay: &ReplayGuard,
    envelope: &SealedEnvelope,
) -> Result<Zeroizing<Vec<u8>>, Error> {
    open_for_reply(
        recipient,
        expected_space_id,
        expected_purpose,
        replay,
        envelope,
    )
    .map(|(plaintext, _)| plaintext)
}

/// [`open`], with the key to seal the answer with.
pub fn open_for_reply(
    recipient: &MachineKeypair,
    expected_space_id: &str,
    expected_purpose: &str,
    replay: &ReplayGuard,
    envelope: &SealedEnvelope,
) -> Result<(Zeroizing<Vec<u8>>, ReplyKey), Error> {
    if envelope.space_id != expected_space_id {
        return Err(Error::WrongContext("space_id"));
    }
    if envelope.purpose != expected_purpose {
        return Err(Error::WrongContext("purpose"));
    }
    if now_secs().abs_diff(envelope.created_at) > MAX_AGE_SECS {
        return Err(Error::Stale);
    }
    let ad = aad(
        &envelope.space_id,
        &envelope.purpose,
        envelope.created_at,
        &envelope.sender_pub,
    );
    let id = replay_id(&ad, &envelope.nonce);
    if replay.contains(&id) {
        return Err(Error::Replay);
    }
    let shared = agree(&recipient.secret, &envelope.sender_pub)?;
    let key = derive_key(
        &shared,
        REQUEST_SALT,
        &[&envelope.sender_pub, &recipient.public.0],
    );
    let plaintext = cipher(&key)
        .decrypt(
            &XNonce::from(envelope.nonce),
            Payload {
                msg: &envelope.ciphertext,
                aad: &ad,
            },
        )
        .map(Zeroizing::new)
        .map_err(|_| Error::Tampered)?;
    // Only now: a forged envelope must not use up a real one's place.
    replay.record(id, envelope.created_at)?;
    let reply = ReplyKey::new(
        &shared,
        &recipient.public.0,
        &envelope.sender_pub,
        &envelope.nonce,
        &ad,
    );
    Ok((plaintext, reply))
}

/// Fixed 8-byte prefix on every [`SealedEnvelope::to_bytes`] wire form, so a
/// receiver can tell a sealed envelope apart from a legacy plaintext
/// payload (a teleport bundle's own tar-ish header, a raw password string)
/// by its first 8 bytes alone, without attempting to parse either.
pub const MAGIC: &[u8; 8] = b"CUASEAL1";

/// Well-known `purpose` strings, shared by every sender and the guest's
/// unseal, so both sides always agree on the exact string without
/// duplicating a literal in each crate.
pub mod purpose {
    /// A teleport session bundle delivered through
    /// `TeleportService.ImportSession` (`cua_teleport::send::upload_bundle`
    /// and its unseal in `cua-spacesd-server`).
    pub const TELEPORT_BUNDLE: &str = "teleport.bundle";
    /// A Keyvault site login: the driver call that types the password,
    /// delivered through `DriverService.CallSealedTool`
    /// (`cua_spaces_ext::daemon::site_login` and its unseal in
    /// `cua-spacesd-server`).
    pub const KEYVAULT_SITE_LOGIN: &str = "keyvault.site_login";
}

/// The capability of a guest that opens [`purpose::KEYVAULT_SITE_LOGIN`]
/// envelopes. A guest can report a sealed-delivery key without it (images
/// from before `DriverService.CallSealedTool`), so a sender checks both.
pub const SEALED_CALL_FEATURE: &str = "driver.sealed_call";

/// Whether `bytes` starts with [`MAGIC`]: a cheap check before attempting
/// [`SealedEnvelope::from_bytes`].
pub fn looks_sealed(bytes: &[u8]) -> bool {
    bytes.len() >= MAGIC.len() && &bytes[..MAGIC.len()] == MAGIC
}

impl SealedEnvelope {
    /// Self-describing wire bytes: [`MAGIC`], then version, then
    /// length-prefixed fields. This is what actually crosses the relay; it
    /// contains no plaintext.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(
            MAGIC.len()
                + 1
                + 32
                + 24
                + 2
                + self.space_id.len()
                + 2
                + self.purpose.len()
                + 8
                + 4
                + self.ciphertext.len(),
        );
        out.extend_from_slice(MAGIC);
        out.push(VERSION);
        out.extend_from_slice(&self.sender_pub);
        out.extend_from_slice(&self.nonce);
        out.extend_from_slice(&(self.space_id.len() as u16).to_be_bytes());
        out.extend_from_slice(self.space_id.as_bytes());
        out.extend_from_slice(&(self.purpose.len() as u16).to_be_bytes());
        out.extend_from_slice(self.purpose.as_bytes());
        out.extend_from_slice(&self.created_at.to_be_bytes());
        out.extend_from_slice(&(self.ciphertext.len() as u32).to_be_bytes());
        out.extend_from_slice(&self.ciphertext);
        out
    }

    /// Parses [`Self::to_bytes`]'s format.
    pub fn from_bytes(raw: &[u8]) -> Result<Self, Error> {
        if !looks_sealed(raw) {
            return Err(Error::Malformed("missing sealed-envelope magic"));
        }
        let mut r = Cursor(&raw[MAGIC.len()..]);
        let version = r.u8()?;
        if version != VERSION {
            return Err(Error::Malformed("unknown envelope version"));
        }
        let sender_pub: [u8; 32] = r.array()?;
        let nonce: [u8; 24] = r.array()?;
        let space_id_len = r.u16()? as usize;
        let space_id = r.utf8(space_id_len)?;
        let purpose_len = r.u16()? as usize;
        let purpose = r.utf8(purpose_len)?;
        let created_at = r.u64()?;
        let ct_len = r.u32()? as usize;
        if ct_len > MAX_PLAINTEXT_LEN + 64 {
            return Err(Error::TooLarge("ciphertext"));
        }
        let ciphertext = r.bytes(ct_len)?.to_vec();
        r.end()?;
        Ok(Self {
            sender_pub,
            nonce,
            space_id,
            purpose,
            created_at,
            ciphertext,
        })
    }

    /// The machine (Space) id this was sealed for, without decrypting (the
    /// relay, or a router, may read this -- it is associated data, not
    /// secret).
    pub fn space_id(&self) -> &str {
        &self.space_id
    }

    /// The purpose string this was sealed for.
    pub fn purpose(&self) -> &str {
        &self.purpose
    }
}

struct Cursor<'a>(&'a [u8]);

impl<'a> Cursor<'a> {
    fn bytes(&mut self, n: usize) -> Result<&'a [u8], Error> {
        if self.0.len() < n {
            return Err(Error::Malformed("truncated"));
        }
        let (head, tail) = self.0.split_at(n);
        self.0 = tail;
        Ok(head)
    }

    fn u8(&mut self) -> Result<u8, Error> {
        Ok(self.bytes(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, Error> {
        Ok(u16::from_be_bytes(self.bytes(2)?.try_into().unwrap()))
    }

    fn u64(&mut self) -> Result<u64, Error> {
        Ok(u64::from_be_bytes(self.bytes(8)?.try_into().unwrap()))
    }

    fn u32(&mut self) -> Result<u32, Error> {
        Ok(u32::from_be_bytes(self.bytes(4)?.try_into().unwrap()))
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], Error> {
        Ok(self.bytes(N)?.try_into().unwrap())
    }

    fn utf8(&mut self, n: usize) -> Result<String, Error> {
        std::str::from_utf8(self.bytes(n)?)
            .map(str::to_owned)
            .map_err(|_| Error::Malformed("not UTF-8"))
    }

    fn end(&self) -> Result<(), Error> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(Error::Malformed("trailing bytes"))
        }
    }
}

/// Rejects a re-sent envelope. Only envelopes that opened are remembered,
/// each until its `created_at` is too old for [`open`] to accept it anyway,
/// and at most [`MAX_REPLAY_ENTRIES`] of them: past that nothing more opens
/// until the oldest expire.
pub struct ReplayGuard {
    capacity: usize,
    /// Each envelope's [`replay_id`] and the last second it can still open.
    seen: std::sync::Mutex<HashMap<[u8; 32], u64>>,
    /// The latest such second of any envelope that was dropped from `seen`
    /// (written with `seen` locked). One that could open no longer than that
    /// may be one of them, whatever the clock says now.
    forgotten: std::sync::atomic::AtomicU64,
}

/// Most envelopes a [`ReplayGuard`] remembers at once.
pub const MAX_REPLAY_ENTRIES: usize = 4096;

/// What makes an envelope unique: everything it authenticates, the sender's
/// one-time key included, and its nonce.
fn replay_id(aad: &[u8], nonce: &[u8; 24]) -> [u8; 32] {
    use sha2::Digest as _;
    let mut hasher = Sha256::new();
    hasher.update(nonce);
    hasher.update(aad);
    hasher.finalize().into()
}

impl Default for ReplayGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl ReplayGuard {
    /// An empty guard.
    pub fn new() -> Self {
        Self::with_capacity(MAX_REPLAY_ENTRIES)
    }

    fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity,
            seen: std::sync::Mutex::default(),
            forgotten: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Whether this envelope was opened before. Remembers nothing.
    fn contains(&self, id: &[u8; 32]) -> bool {
        self.seen.lock().expect("replay guard").contains_key(id)
    }

    /// Remembers an envelope that opened. An error when it already had (two
    /// copies opened at once), when it may be one already forgotten (the
    /// clock was set back, or it expired while it was being opened) or when
    /// there is no room to.
    fn record(&self, id: [u8; 32], created_at: u64) -> Result<(), Error> {
        use std::sync::atomic::Ordering::Relaxed;
        let now = now_secs();
        let until = created_at.saturating_add(MAX_AGE_SECS);
        let mut seen = self.seen.lock().expect("replay guard");
        seen.retain(|_, until| {
            let live = now <= *until;
            if !live {
                self.forgotten.fetch_max(*until, Relaxed);
            }
            live
        });
        if seen.contains_key(&id) {
            return Err(Error::Replay);
        }
        if until <= self.forgotten.load(Relaxed) {
            return Err(Error::Stale);
        }
        if seen.len() >= self.capacity {
            return Err(Error::ReplayGuardFull);
        }
        seen.insert(id, until);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tampering_fails() {
        let machine = MachineKeypair::generate();
        let replay = ReplayGuard::new();
        let mut envelope = seal(
            machine.public(),
            "space-1",
            "teleport.bundle",
            b"bundle bytes",
        )
        .unwrap();
        // Flip a bit in the ciphertext.
        envelope.ciphertext[0] ^= 1;
        assert_eq!(
            open(&machine, "space-1", "teleport.bundle", &replay, &envelope),
            Err(Error::Tampered)
        );
        // Flipping a bit in the sender's ephemeral key (also AAD) fails too.
        let mut envelope2 = seal(
            machine.public(),
            "space-1",
            "teleport.bundle",
            b"bundle bytes",
        )
        .unwrap();
        envelope2.sender_pub[0] ^= 1;
        assert_eq!(
            open(
                &machine,
                "space-1",
                "teleport.bundle",
                &ReplayGuard::new(),
                &envelope2
            ),
            Err(Error::Tampered)
        );
        // A bundle sealed for one Space id does not open as another's.
        let envelope3 = seal(machine.public(), "space-1", "teleport.bundle", b"x").unwrap();
        assert_eq!(
            open(
                &machine,
                "space-2",
                "teleport.bundle",
                &ReplayGuard::new(),
                &envelope3
            ),
            Err(Error::WrongContext("space_id"))
        );
    }

    #[test]
    fn the_wrong_machine_key_fails() {
        let machine = MachineKeypair::generate();
        let other = MachineKeypair::generate();
        let envelope = seal(
            machine.public(),
            "space-1",
            "keyvault.site_login",
            b"s3cret",
        )
        .unwrap();
        assert_eq!(
            open(
                &other,
                "space-1",
                "keyvault.site_login",
                &ReplayGuard::new(),
                &envelope
            ),
            Err(Error::Tampered)
        );
    }

    #[test]
    fn replays_are_rejected() {
        let machine = MachineKeypair::generate();
        let replay = ReplayGuard::new();
        let envelope = seal(
            machine.public(),
            "space-1",
            "keyvault.site_login",
            b"s3cret",
        )
        .unwrap();
        assert!(
            open(
                &machine,
                "space-1",
                "keyvault.site_login",
                &replay,
                &envelope
            )
            .is_ok()
        );
        assert_eq!(
            open(
                &machine,
                "space-1",
                "keyvault.site_login",
                &replay,
                &envelope
            ),
            Err(Error::Replay)
        );
    }

    #[test]
    fn a_stale_envelope_is_refused() {
        let machine = MachineKeypair::generate();
        // created_at is AAD, so an attacker cannot just edit a fresh
        // envelope's timestamp (that fails the tag, see
        // a_mutated_created_at_fails_the_tag below); simulate a genuinely
        // old envelope instead, sealed with a backdated clock.
        let old = seal_at(
            machine.public(),
            "space-1",
            "keyvault.site_login",
            b"s3cret",
            now_secs() - MAX_AGE_SECS - 60,
        );
        assert_eq!(
            open(
                &machine,
                "space-1",
                "keyvault.site_login",
                &ReplayGuard::new(),
                &old
            ),
            Err(Error::Stale)
        );
    }

    /// Test-only: seal with an explicit `created_at` (a real sender always
    /// uses [`seal`], which stamps now).
    fn seal_at(
        recipient: MachinePublicKey,
        space_id: &str,
        purpose: &str,
        plaintext: &[u8],
        created_at: u64,
    ) -> SealedEnvelope {
        let mut eph_bytes = [0u8; 32];
        OsRng.try_fill_bytes(&mut eph_bytes).unwrap();
        let ephemeral = StaticSecret::from(eph_bytes);
        let sender_pub = PublicKey::from(&ephemeral).to_bytes();
        let shared = agree(&ephemeral, &recipient.0).unwrap();
        let key = derive_key(&shared, REQUEST_SALT, &[&sender_pub, &recipient.0]);
        let mut nonce_bytes = [0u8; 24];
        OsRng.try_fill_bytes(&mut nonce_bytes).unwrap();
        let ad = aad(space_id, purpose, created_at, &sender_pub);
        let ciphertext = cipher(&key)
            .encrypt(
                &XNonce::from(nonce_bytes),
                Payload {
                    msg: plaintext,
                    aad: &ad,
                },
            )
            .unwrap();
        SealedEnvelope {
            sender_pub,
            nonce: nonce_bytes,
            space_id: space_id.to_owned(),
            purpose: purpose.to_owned(),
            created_at,
            ciphertext,
        }
    }

    #[test]
    fn a_mutated_created_at_fails_the_tag() {
        let machine = MachineKeypair::generate();
        let mut envelope = seal(
            machine.public(),
            "space-1",
            "keyvault.site_login",
            b"s3cret",
        )
        .unwrap();
        // A clearly different value, not just "now" again (which could
        // coincide with the original within the same second and make this
        // assertion vacuous).
        envelope.created_at = envelope.created_at.wrapping_add(1);
        assert_eq!(
            open(
                &machine,
                "space-1",
                "keyvault.site_login",
                &ReplayGuard::new(),
                &envelope
            ),
            Err(Error::Tampered)
        );
    }

    #[test]
    fn relay_visible_bytes_contain_no_plaintext() {
        let machine = MachineKeypair::generate();
        let secret = b"hunter2-this-is-the-real-password";
        let envelope = seal(machine.public(), "space-1", "keyvault.site_login", secret).unwrap();
        let wire = envelope.to_bytes();
        // The exact secret, any byte rotation of it, and its own bytes
        // reversed do not appear in what crosses the relay.
        assert!(!contains_subslice(&wire, secret));
        let mut reversed = secret.to_vec();
        reversed.reverse();
        assert!(!contains_subslice(&wire, &reversed));
        // Sanity: the harness itself can find a needle when one truly is
        // there, so the assertions above are not vacuous.
        let mut haystack = wire.clone();
        haystack.extend_from_slice(secret);
        assert!(contains_subslice(&haystack, secret));
    }

    fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    #[test]
    fn the_magic_prefix_tells_sealed_bytes_from_plaintext() {
        let machine = MachineKeypair::generate();
        let envelope = seal(machine.public(), "tp-1", "teleport.bundle", b"x").unwrap();
        let wire = envelope.to_bytes();
        assert!(wire.starts_with(MAGIC));
        assert!(looks_sealed(&wire));
        // A legacy plaintext bundle (or any other payload) does not.
        assert!(!looks_sealed(b"PK\x03\x04 a plain tar-ish bundle header"));
        assert!(!looks_sealed(b"short"));
        assert!(SealedEnvelope::from_bytes(b"not sealed at all").is_err());
    }

    #[test]
    fn wire_round_trip_through_bytes() {
        let machine = MachineKeypair::generate();
        let envelope = seal(
            machine.public(),
            "space-1",
            "teleport.bundle",
            b"bundle bytes",
        )
        .unwrap();
        let wire = envelope.to_bytes();
        let parsed = SealedEnvelope::from_bytes(&wire).unwrap();
        assert_eq!(parsed, envelope);
        let opened = open(
            &machine,
            "space-1",
            "teleport.bundle",
            &ReplayGuard::new(),
            &parsed,
        )
        .unwrap();
        assert_eq!(&opened[..], b"bundle bytes");
    }

    #[cfg(unix)]
    #[test]
    fn new_key_and_pin_folders_are_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        MachineKeypair::load_or_create(&dir.path().join("a/keys/machine.key")).unwrap();
        let pins = PinStore::open(dir.path().join("b/pins")).unwrap();
        pins.pin("space-1", MachineKeypair::generate().public())
            .unwrap();
        for made in ["a", "a/keys", "b"] {
            let mode = std::fs::metadata(dir.path().join(made))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700, "{made}");
        }
    }

    #[test]
    fn keypair_persists_0600_and_pin_store_is_tofu() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("machine.key");
        let a = MachineKeypair::load_or_create(&key_path).unwrap();
        let b = MachineKeypair::load_or_create(&key_path).unwrap();
        assert_eq!(a.public(), b.public());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        let pins = PinStore::open(dir.path().join("pins")).unwrap();
        assert!(!pins.is_pinned("space-1"));
        pins.pin("space-1", a.public()).unwrap();
        assert!(pins.is_pinned("space-1"));
        assert_eq!(pins.get("space-1"), Some(a.public()));
        // Re-pinning the same key is fine (idempotent).
        pins.pin("space-1", a.public()).unwrap();
        // A different key for an already-pinned id is refused.
        let other = MachineKeypair::generate();
        assert!(pins.pin("space-1", other.public()).is_err());
        assert_eq!(pins.get("space-1"), Some(a.public()));
        // Persists.
        let reopened = PinStore::open(dir.path().join("pins")).unwrap();
        assert_eq!(reopened.get("space-1"), Some(a.public()));
        reopened.unpin("space-1").unwrap();
        assert!(!reopened.is_pinned("space-1"));
        // With its last pin gone the store is a new one again.
        let empty = PinStore::open(dir.path().join("pins")).unwrap();
        assert!(!empty.is_pinned("space-1"));
        empty.pin("space-1", other.public()).unwrap();
    }

    const KEY: MachinePublicKey = MachinePublicKey([7; 32]);
    const OTHER: MachinePublicKey = MachinePublicKey([9; 32]);

    #[test]
    fn a_store_without_pins_or_with_conflicting_ones_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pins");
        let (a, b) = (KEY.to_base64url(), OTHER.to_base64url());
        let conflict = format!("m1 {a}\nm2 {b}\nm1 {b}");
        let (one, two) = (guest_id(KEY, "a"), guest_id(KEY, "b"));
        let guests = format!("m1 {a} {one}\nm1 {a} {two}");
        for (raw, why) in [
            ("", "it is empty"),
            ("\n", "it is empty"),
            ("   ", "it is empty"),
            (" \n\t\r\n", "it is empty"),
            (conflict.as_str(), "m1 has two different keys"),
            (guests.as_str(), "m1 has two different keys or guests"),
        ] {
            std::fs::write(&path, raw).unwrap();
            let Err(e) = PinStore::open(path.clone()) else {
                panic!("{raw:?} opened");
            };
            assert!(e.to_string().contains(why), "{raw:?}: {e}");
            assert_eq!(std::fs::read(&path).unwrap(), raw.as_bytes());
        }
        // The same pin twice says one thing.
        std::fs::write(&path, format!("m1 {a}\nm1 {a}\n")).unwrap();
        assert_eq!(PinStore::open(path).unwrap().get("m1"), Some(KEY));
    }

    /// Two stores opened before either saved, as two sending processes do.
    #[test]
    fn stores_open_at_the_same_time_keep_each_others_pins() {
        let dir = tempfile::tempdir().unwrap();
        // First use: the directory is not there yet either.
        let path = dir.path().join("new/home/pins");
        let first = PinStore::open(path.clone()).unwrap();
        let second = PinStore::open(path.clone()).unwrap();
        first.pin("m1", KEY).unwrap();
        second.pin("m2", OTHER).unwrap();
        let third = PinStore::open(path.clone()).unwrap();
        assert_eq!(third.get("m1"), Some(KEY));
        assert_eq!(third.get("m2"), Some(OTHER));
        // A pin another store saved counts, though this one never read it.
        assert!(first.pin("m2", KEY).is_err());
        assert_eq!(first.get("m2"), Some(OTHER));
        // A store that went away is not started over.
        std::fs::remove_file(&path).unwrap();
        let e = first.pin("m3", KEY).unwrap_err().to_string();
        assert!(e.contains("removed while in use"), "{e}");
        assert!(!path.exists());
    }

    /// Two long-lived senders: one removes the last pin, the other goes on.
    #[test]
    fn a_store_another_sender_emptied_still_works() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pins");
        let first = PinStore::open(path.clone()).unwrap();
        first.pin("m1", KEY).unwrap();
        let second = PinStore::open(path.clone()).unwrap();
        second.unpin("m1").unwrap();
        assert!(!path.exists());
        first.pin("m2", OTHER).unwrap();
        assert!(!first.is_pinned("m1"));
        let third = PinStore::open(path.clone()).unwrap();
        assert_eq!(third.get("m1"), None);
        assert_eq!(third.get("m2"), Some(OTHER));
        // A store taken away after that is still noticed.
        std::fs::remove_file(&path).unwrap();
        let e = first.pin("m3", KEY).unwrap_err().to_string();
        assert!(e.contains("removed while in use"), "{e}");
    }

    #[test]
    fn pins_saved_from_many_threads_are_all_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new/pins");
        let start = std::sync::Barrier::new(16);
        std::thread::scope(|s| {
            for i in 0..16u8 {
                let (path, start) = (&path, &start);
                s.spawn(move || {
                    let pins = PinStore::open(path.clone()).unwrap();
                    start.wait();
                    pins.pin(&format!("m{i}"), MachinePublicKey([i + 2; 32]))
                        .unwrap();
                });
            }
        });
        let pins = PinStore::open(path.clone()).unwrap();
        for i in 0..16u8 {
            assert_eq!(
                pins.get(&format!("m{i}")),
                Some(MachinePublicKey([i + 2; 32]))
            );
        }
        #[cfg(unix)]
        for file in [path.clone(), dir.path().join("new/pins.lock")] {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{}", file.display());
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_lock_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pins");
        let target = dir.path().join("elsewhere");
        std::os::unix::fs::symlink(&target, dir.path().join("pins.lock")).unwrap();
        let pins = PinStore::open(path.clone()).unwrap();
        assert!(pins.pin("m1", KEY).is_err());
        assert!(!target.exists() && !path.exists());
        assert_eq!(pins.get("m1"), None);
    }

    /// Senders pin the key a guest reports, so two first uses at once must
    /// not end up with a key each.
    #[test]
    fn concurrent_first_uses_get_the_key_that_was_saved() {
        let dir = tempfile::tempdir().unwrap();
        for round in 0..20 {
            let path = dir.path().join(format!("{round}/machine-seal.key"));
            let start = std::sync::Barrier::new(16);
            let keys: Vec<_> = std::thread::scope(|s| {
                let uses: Vec<_> = (0..16)
                    .map(|_| {
                        s.spawn(|| {
                            start.wait();
                            MachineKeypair::load_or_create(&path).unwrap().public()
                        })
                    })
                    .collect();
                uses.into_iter().map(|u| u.join().unwrap()).collect()
            });
            let saved = MachineKeypair::load_or_create(&path).unwrap().public();
            assert!(keys.iter().all(|k| *k == saved), "round {round}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_key_file_others_can_read_is_made_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine-seal.key");
        let key = MachineKeypair::load_or_create(&path).unwrap().public();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(MachineKeypair::load_or_create(&path).unwrap().public(), key);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_key_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let theirs = dir.path().join("theirs");
        std::fs::write(&theirs, [7; 32]).unwrap();
        let path = dir.path().join("machine-seal.key");
        std::os::unix::fs::symlink(&theirs, &path).unwrap();
        let e = MachineKeypair::load_or_create(&path).err().unwrap();
        assert!(e.to_string().contains("symlink"), "{e}");
    }

    #[test]
    fn a_key_file_of_another_length_is_refused_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine-seal.key");
        for len in [0, 31, 33, 4096] {
            std::fs::write(&path, vec![7; len]).unwrap();
            assert!(MachineKeypair::load_or_create(&path).is_err(), "{len}");
            assert_eq!(std::fs::read(&path).unwrap().len(), len);
        }
    }

    #[test]
    fn regenerate_replaces_the_key_and_the_old_one_no_longer_opens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine-seal.key");
        let old = MachineKeypair::load_or_create(&path).unwrap();
        let sealed = seal(old.public(), "space-1", "p", b"for the old machine").unwrap();
        let new = MachineKeypair::regenerate(&path, b"caller entropy").unwrap();
        assert_ne!(old.public(), new.public());
        // Persisted: a restart loads the new key, not the old one.
        assert_eq!(
            MachineKeypair::load_or_create(&path).unwrap().public(),
            new.public()
        );
        assert!(open(&new, "space-1", "p", &ReplayGuard::new(), &sealed).is_err());
        // Two keys mixed with the same extra bytes still differ (OS randomness).
        assert_ne!(
            MachineKeypair::generate_mixed(b"same").public(),
            MachineKeypair::generate_mixed(b"same").public()
        );
    }

    #[test]
    fn base64url_round_trips() {
        let machine = MachineKeypair::generate();
        let s = machine.public().to_base64url();
        assert_eq!(
            MachinePublicKey::from_base64url(&s).unwrap(),
            machine.public()
        );
    }

    /// The points of order 1, 2, 4 and 8 on Curve25519 and its twist, in
    /// every encoding of 255 bits.
    fn low_order_points() -> Vec<[u8; 32]> {
        let filled = |first: u8, rest: u8, last: u8| {
            let mut p = [rest; 32];
            p[0] = first;
            p[31] = last;
            p
        };
        let mut points = vec![
            [0; 32],
            filled(1, 0, 0),
            [
                0xe0, 0xeb, 0x7a, 0x7c, 0x3b, 0x41, 0xb8, 0xae, 0x16, 0x56, 0xe3, 0xfa, 0xf1, 0x9f,
                0xc4, 0x6a, 0xda, 0x09, 0x8d, 0xeb, 0x9c, 0x32, 0xb1, 0xfd, 0x86, 0x62, 0x05, 0x16,
                0x5f, 0x49, 0xb8, 0x00,
            ],
            [
                0x5f, 0x9c, 0x95, 0xbc, 0xa3, 0x50, 0x8c, 0x24, 0xb1, 0xd0, 0xb1, 0x55, 0x9c, 0x83,
                0xef, 0x5b, 0x04, 0x44, 0x5c, 0xc4, 0x58, 0x1c, 0x8e, 0x86, 0xd8, 0x22, 0x4e, 0xdd,
                0xd0, 0x9f, 0x11, 0x57,
            ],
            // p - 1, p and p + 1.
            filled(0xec, 0xff, 0x7f),
            filled(0xed, 0xff, 0x7f),
            filled(0xee, 0xff, 0x7f),
        ];
        // X25519 ignores the top bit.
        for mut p in points.clone() {
            p[31] |= 0x80;
            points.push(p);
        }
        points
    }

    #[test]
    fn a_low_order_key_is_never_made_pinned_or_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pins");
        for point in low_order_points() {
            assert_eq!(MachinePublicKey::from_bytes(point), Err(Error::WeakKey));
            let text = b64().encode(point);
            assert_eq!(
                MachinePublicKey::from_base64url(&text),
                Err(Error::WeakKey),
                "{text}"
            );
            std::fs::write(&path, format!("space-1 {text}")).unwrap();
            assert_eq!(PinStore::open(path.clone()).err(), Some(Error::WeakKey));
        }
        let good = MachineKeypair::generate().public();
        assert_eq!(MachinePublicKey::from_bytes(good.to_bytes()), Ok(good));
    }

    #[test]
    fn neither_end_accepts_a_low_order_point() {
        let machine = MachineKeypair::generate();
        for point in low_order_points() {
            // Not a key the API can make: `seal` checks for itself.
            assert_eq!(
                seal(MachinePublicKey(point), "space-1", "p", b"x").err(),
                Some(Error::WeakKey)
            );
            // Anyone can work out the secret such a sender key leads to, so
            // the tag of this envelope is right.
            let shared = StaticSecret::from([7; 32]).diffie_hellman(&PublicKey::from(point));
            let key = derive_key(&shared, REQUEST_SALT, &[&point, &machine.public().0]);
            let created_at = now_secs();
            let payload = Payload {
                msg: b"forged",
                aad: &aad("space-1", "p", created_at, &point),
            };
            let envelope = SealedEnvelope {
                sender_pub: point,
                nonce: [1; 24],
                space_id: "space-1".into(),
                purpose: "p".into(),
                created_at,
                ciphertext: cipher(&key)
                    .encrypt(&XNonce::from([1; 24]), payload)
                    .unwrap(),
            };
            assert_eq!(
                open(&machine, "space-1", "p", &ReplayGuard::new(), &envelope),
                Err(Error::WeakKey)
            );
        }
    }

    #[test]
    fn a_forged_envelope_does_not_use_up_a_real_ones_place() {
        let machine = MachineKeypair::generate();
        let replay = ReplayGuard::new();
        let real = seal(machine.public(), "space-1", "p", b"real").unwrap();
        // The same nonce and fields with another body; and the same nonce,
        // properly sealed by someone else.
        let mut forged = real.clone();
        forged.ciphertext[0] ^= 1;
        assert_eq!(
            open(&machine, "space-1", "p", &replay, &forged),
            Err(Error::Tampered)
        );
        assert!(replay.seen.lock().unwrap().is_empty());
        replay
            .record(
                replay_id(&aad("space-1", "p", real.created_at, &[9; 32]), &real.nonce),
                real.created_at,
            )
            .unwrap();
        assert!(open(&machine, "space-1", "p", &replay, &real).is_ok());
        assert_eq!(
            open(&machine, "space-1", "p", &replay, &real),
            Err(Error::Replay)
        );
    }

    #[test]
    fn a_full_replay_guard_refuses_until_entries_expire() {
        let machine = MachineKeypair::generate();
        let replay = ReplayGuard::with_capacity(2);
        let fresh = || seal(machine.public(), "space-1", "p", b"x").unwrap();
        let (a, b, c) = (fresh(), fresh(), fresh());
        for envelope in [&a, &b] {
            assert!(open(&machine, "space-1", "p", &replay, envelope).is_ok());
        }
        assert_eq!(
            open(&machine, "space-1", "p", &replay, &c),
            Err(Error::ReplayGuardFull)
        );
        assert_eq!(replay.seen.lock().unwrap().len(), 2);
        // What it holds is still refused as a replay, and nothing was
        // dropped to make room.
        for envelope in [&a, &b] {
            assert_eq!(
                open(&machine, "space-1", "p", &replay, envelope),
                Err(Error::Replay)
            );
        }
        for until in replay.seen.lock().unwrap().values_mut() {
            *until = now_secs() - 1;
        }
        assert!(open(&machine, "space-1", "p", &replay, &c).is_ok());
        assert_eq!(replay.seen.lock().unwrap().len(), 1);
    }

    /// A sender whose clock is ahead makes envelopes that open for longer
    /// than [`MAX_AGE_SECS`] from now; they are remembered as long.
    #[test]
    fn an_envelope_is_remembered_for_as_long_as_it_opens() {
        let machine = MachineKeypair::generate();
        let replay = ReplayGuard::new();
        let ahead = now_secs() + MAX_AGE_SECS - 10;
        let envelope = seal_at(machine.public(), "space-1", "p", b"x", ahead);
        assert!(open(&machine, "space-1", "p", &replay, &envelope).is_ok());
        let seen = replay.seen.lock().unwrap();
        assert_eq!(
            seen.values().copied().collect::<Vec<_>>(),
            [ahead + MAX_AGE_SECS]
        );
    }

    /// The clock went on and was set back (a resumed or resynced VM), or the
    /// envelope expired between its age check and its being remembered.
    #[test]
    fn a_forgotten_envelope_is_never_taken_for_a_new_one() {
        let replay = ReplayGuard::new();
        let now = now_secs();
        let old = now - MAX_AGE_SECS - 5;
        assert_eq!(replay.record([1; 32], old), Ok(()));
        // Drops the first, which is past its time.
        assert_eq!(replay.record([2; 32], now), Ok(()));
        assert_eq!(replay.record([1; 32], old), Err(Error::Stale));
        // A new envelope is not held up by it.
        assert_eq!(replay.record([3; 32], now - 60), Ok(()));
    }

    #[test]
    fn an_answer_over_the_size_limit_is_refused_before_decrypting() {
        let machine = MachineKeypair::generate();
        let (_, key) = seal_for_reply(machine.public(), "space-1", "p", b"x").unwrap();
        let huge = vec![0; 24 + MAX_PLAINTEXT_LEN + 17];
        assert_eq!(key.open(&huge), Err(Error::TooLarge("ciphertext")));
    }

    #[test]
    fn only_the_two_ends_can_seal_and_open_an_answer() {
        let machine = MachineKeypair::generate();
        let exchange = || {
            let (envelope, theirs) =
                seal_for_reply(machine.public(), "space-1", "p", b"call").unwrap();
            let (call, ours) =
                open_for_reply(&machine, "space-1", "p", &ReplayGuard::new(), &envelope).unwrap();
            assert_eq!(&call[..], b"call");
            (envelope, theirs, ours)
        };
        let (_, theirs, ours) = exchange();
        let wire = ours.seal(b"hunter2 was refused").unwrap();
        assert!(!contains_subslice(&wire, b"hunter2"));
        assert_eq!(&theirs.open(&wire).unwrap()[..], b"hunter2 was refused");

        // Altered, cut short, or the answer to another envelope.
        let (_, theirs, ours) = exchange();
        let mut altered = ours.seal(b"ok").unwrap();
        *altered.last_mut().unwrap() ^= 1;
        assert_eq!(theirs.open(&altered), Err(Error::Tampered));
        let (_, theirs, _) = exchange();
        assert_eq!(theirs.open(&[0; 23]), Err(Error::Malformed("truncated")));
        let (_, theirs, _) = exchange();
        assert_eq!(theirs.open(&wire), Err(Error::Tampered));

        // The envelope sent back as its own answer.
        let (envelope, theirs, _) = exchange();
        let echoed = [envelope.nonce.as_slice(), &envelope.ciphertext].concat();
        assert_eq!(theirs.open(&echoed), Err(Error::Tampered));
    }

    #[test]
    fn a_guest_with_a_copied_key_is_another_guest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine-seal.key");
        let original = MachineKeypair::load_or_create(&path).unwrap();
        let clone = MachineKeypair::load_or_create(&path).unwrap();
        assert_eq!(original.public(), clone.public());
        let a = guest_id(original.public(), "machine-a");
        let b = guest_id(clone.public(), "machine-b");
        assert_ne!(a, b);
        assert!(is_guest_id(&a) && is_guest_id(&b));
        assert!(!a.contains("machine-a"));
        let envelope = seal(original.public(), &a, "p", b"x").unwrap();
        assert_eq!(
            open(&clone, &b, "p", &ReplayGuard::new(), &envelope),
            Err(Error::WrongContext("space_id"))
        );
        assert!(open(&original, &a, "p", &ReplayGuard::new(), &envelope).is_ok());

        // The pin tells the two apart as well, and holds after a restart.
        let pins = dir.path().join("pins");
        let store = PinStore::open(pins.clone()).unwrap();
        store.pin_guest("relay:one", original.public(), &a).unwrap();
        let store = PinStore::open(pins).unwrap();
        store.pin_guest("relay:one", original.public(), &a).unwrap();
        assert_eq!(
            store.pin_guest("relay:one", clone.public(), &b),
            Err(Error::PinMismatch("relay:one".into()))
        );
        // Nothing reported by a guest can write a line of its own.
        for bad in ["", "x", &format!("{}\nrelay:two", &a[..33])] {
            assert!(store.pin_guest("relay:two", clone.public(), bad).is_err());
        }
        assert!(store.pin("relay: two", clone.public()).is_err());
        assert!(!store.is_pinned("relay:two"));
    }
}
