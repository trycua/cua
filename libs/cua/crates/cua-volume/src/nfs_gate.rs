// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What stands between an NFS client and the NFS server.
//!
//! nfsserve listens on TCP and answers whoever connects, without looking at
//! the caller. Its port here answers nothing useful on its own: mounting
//! takes a random [`Gate::mount_key`], and every file handle carries a
//! secret (see [`crate::nfs::HandleKey`]). Clients reach it through
//! [`Gate::relay`], which puts the key into their MOUNT calls and, on this
//! machine's own mount, refuses calls made for another user.
//!
//! The user in a call (AUTH_UNIX) is only a claim. It counts on this
//! machine's mount because only the kernel can connect there, and its NFS
//! client fills the user in. macOS sends MOUNT as root whoever runs
//! `mount_nfs`, so another user's mount gets past that call and fails at
//! the next one, made as them.

use std::io;
use std::net::Ipv4Addr;
use std::sync::Arc;

use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::net::TcpStream;
use tokio::sync::Mutex;

/// Set in a record fragment's length when it is the record's last.
const LAST: u32 = 1 << 31;
/// Largest fragment taken, and largest record: a 1 MiB write and room for its
/// header. nfsserve keeps a record in memory until its last fragment.
const MAX_FRAGMENT: usize = 8 << 20;
/// Holds any call header (two credentials of at most 400 bytes) and a
/// MOUNT path (at most 1024).
const HEAD: usize = 2048;
const BUFFER: usize = 128 << 10;

const MOUNT: u32 = 100_005;
const MOUNT_MNT: u32 = 1;
const AUTH_UNIX: u32 = 1;

/// Where a server's calls go, and who may make them.
#[derive(Clone)]
pub(crate) struct Gate {
    /// The port nfsserve listens on.
    pub port: u16,
    /// The first component of every path nfsserve mounts.
    pub mount_key: Arc<str>,
}

/// A call's header.
#[derive(Debug, PartialEq, Eq)]
struct Call {
    xid: u32,
    prog: u32,
    proc: u32,
    /// The user an AUTH_UNIX credential names.
    uid: Option<u32>,
    /// Where the arguments start.
    args: usize,
}

struct Xdr<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Xdr<'a> {
    fn u32(&mut self) -> Option<u32> {
        let b = self.bytes.get(self.at..self.at + 4)?;
        self.at += 4;
        Some(u32::from_be_bytes(b.try_into().ok()?))
    }

    fn opaque(&mut self) -> Option<&'a [u8]> {
        let len = self.u32()? as usize;
        let b = self.bytes.get(self.at..self.at.checked_add(len)?)?;
        self.at += len.next_multiple_of(4);
        Some(b)
    }
}

fn parse(head: &[u8]) -> Option<Call> {
    const CALL: u32 = 0;
    let mut x = Xdr { bytes: head, at: 0 };
    let xid = x.u32()?;
    if x.u32()? != CALL {
        return None;
    }
    let (_rpc, prog, _vers, proc) = (x.u32()?, x.u32()?, x.u32()?, x.u32()?);
    let (flavor, cred) = (x.u32()?, x.opaque()?);
    let (_verf_flavor, _verf) = (x.u32()?, x.opaque()?);
    let uid = if flavor == AUTH_UNIX {
        let mut c = Xdr { bytes: cred, at: 0 };
        let (_stamp, _machine) = (c.u32()?, c.opaque()?);
        Some(c.u32()?)
    } else {
        None
    };
    Some(Call {
        xid,
        prog,
        proc,
        uid,
        args: x.at,
    })
}

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Pass,
    /// Passes as this record instead.
    Replace(Vec<u8>),
    /// Answered here with an authentication error.
    Deny(u32),
    /// Not a call this gate can judge: the connection ends.
    Hangup,
}

/// Decides on a record from its first bytes. `whole`: `head` is all of it.
/// `owner`: the only user (besides root) whose calls pass; `None` for a
/// guest, whose stream already is its own.
fn judge(head: &[u8], whole: bool, mount_key: &str, owner: Option<u32>) -> Verdict {
    let Some(call) = parse(head) else {
        return Verdict::Hangup;
    };
    // NULL carries nothing, and a client may ping without a credential.
    if let Some(owner) = owner
        && call.proc != 0
        && !call.uid.is_some_and(|u| u == 0 || u == owner)
    {
        return Verdict::Deny(call.xid);
    }
    if call.prog != MOUNT || call.proc != MOUNT_MNT {
        return Verdict::Pass;
    }
    let mut args = Xdr {
        bytes: head,
        at: call.args,
    };
    let Some(path) = args.opaque().filter(|_| whole) else {
        return Verdict::Hangup;
    };
    let mut keyed = format!("/{mount_key}/").into_bytes();
    keyed.extend_from_slice(path.strip_prefix(b"/").unwrap_or(path));
    let mut record = head[..call.args].to_vec();
    record.extend_from_slice(&(keyed.len() as u32).to_be_bytes());
    keyed.resize(keyed.len().next_multiple_of(4), 0);
    record.extend_from_slice(&keyed);
    Verdict::Replace(record)
}

/// The reply that refuses call `xid`: MSG_DENIED, AUTH_ERROR, AUTH_TOOWEAK.
fn denied(xid: u32) -> Vec<u8> {
    [LAST | 20, xid, 1, 1, 1, 5]
        .into_iter()
        .flat_map(u32::to_be_bytes)
        .collect()
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

/// Moves the next `n` bytes from `r` to `w`.
async fn forward<R, W>(r: &mut R, w: &mut W, n: usize) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let moved = tokio::io::copy_buf(&mut (&mut *r).take(n as u64), w).await?;
    if moved < n as u64 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

/// The next fragment's length and whether it ends its record; `None` once
/// the stream has ended.
async fn fragment<R: AsyncBufRead + Unpin>(r: &mut R) -> io::Result<Option<(usize, bool)>> {
    if r.fill_buf().await?.is_empty() {
        return Ok(None);
    }
    let header = r.read_u32().await?;
    let len = (header & !LAST) as usize;
    if len > MAX_FRAGMENT {
        return Err(invalid("oversized RPC fragment"));
    }
    Ok(Some((len, header & LAST != 0)))
}

/// Drops the rest of a record: `rest` more bytes of this fragment and, unless
/// it is the `last`, the fragments after it.
async fn discard<R: AsyncBufRead + Unpin>(
    r: &mut R,
    mut rest: usize,
    mut last: bool,
) -> io::Result<()> {
    loop {
        forward(r, &mut tokio::io::sink(), rest).await?;
        if last {
            return Ok(());
        }
        (rest, last) = fragment(r)
            .await?
            .ok_or(io::Error::from(io::ErrorKind::UnexpectedEof))?;
    }
}

impl Gate {
    /// Carries one client's connection until either side closes it. With an
    /// `owner`, only that user's and root's calls reach the server.
    pub async fn relay<S>(&self, client: S, owner: Option<u32>) -> io::Result<()>
    where
        S: AsyncRead + AsyncWrite + Send,
    {
        let server = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port)).await?;
        server.set_nodelay(true)?;
        let (from_client, to_client) = tokio::io::split(client);
        let (from_server, to_server) = server.into_split();
        let to_client = Arc::new(Mutex::new(to_client));
        tokio::select! {
            r = self.calls(from_client, to_server, to_client.clone(), owner) => r,
            r = replies(from_server, to_client) => r,
        }
    }

    async fn calls(
        &self,
        from_client: impl AsyncRead + Unpin,
        mut to_server: impl AsyncWrite + Unpin,
        to_client: Arc<Mutex<impl AsyncWrite + Unpin>>,
        owner: Option<u32>,
    ) -> io::Result<()> {
        let mut r = BufReader::with_capacity(BUFFER, from_client);
        let mut starts = true;
        let mut record = 0;
        while let Some((len, last)) = fragment(&mut r).await? {
            record = if starts { len } else { record + len };
            if record > MAX_FRAGMENT {
                return Err(invalid("oversized RPC record"));
            }
            let mut head = vec![0u8; if starts { len.min(HEAD) } else { 0 }];
            r.read_exact(&mut head).await?;
            let rest = len - head.len();
            if starts {
                match judge(&head, last && rest == 0, &self.mount_key, owner) {
                    Verdict::Pass => {}
                    Verdict::Replace(record) => head = record,
                    Verdict::Deny(xid) => {
                        // The whole record goes, or its other fragments would
                        // be read as calls.
                        discard(&mut r, rest, last).await?;
                        to_client.lock().await.write_all(&denied(xid)).await?;
                        continue;
                    }
                    Verdict::Hangup => {
                        return Err(invalid("refused an RPC record"));
                    }
                }
            }
            let header = (head.len() + rest) as u32 | if last { LAST } else { 0 };
            head.splice(..0, header.to_be_bytes());
            to_server.write_all(&head).await?;
            forward(&mut r, &mut to_server, rest).await?;
            starts = last;
        }
        Ok(())
    }
}

/// Passes the server's replies on, whole: a refusal goes between two.
async fn replies(
    from_server: impl AsyncRead + Unpin,
    to_client: Arc<Mutex<impl AsyncWrite + Unpin>>,
) -> io::Result<()> {
    let mut r = BufReader::with_capacity(BUFFER, from_server);
    while let Some((len, last)) = fragment(&mut r).await? {
        let header = len as u32 | if last { LAST } else { 0 };
        let mut w = to_client.lock().await;
        w.write_all(&header.to_be_bytes()).await?;
        forward(&mut r, &mut *w, len).await?;
    }
    Ok(())
}

/// An RPC client for tests.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    pub const NFS: u32 = 100_003;
    pub const GETATTR: u32 = 1;

    /// A new call id: nfsserve drops a repeated one as a retransmission.
    pub fn xid() -> u32 {
        use std::sync::atomic::{AtomicU32, Ordering};
        static NEXT: AtomicU32 = AtomicU32::new(1);
        NEXT.fetch_add(1, Ordering::Relaxed)
    }

    pub fn call(xid: u32, prog: u32, proc: u32, uid: Option<u32>, args: &[u8]) -> Vec<u8> {
        let mut words = vec![xid, 0, 2, prog, 3, proc];
        match uid {
            Some(uid) => words.extend([AUTH_UNIX, 20, 0, 0, uid, 20, 0]),
            None => words.extend([0, 0]),
        }
        words.extend([0, 0]);
        let mut b: Vec<u8> = words.into_iter().flat_map(u32::to_be_bytes).collect();
        b.extend_from_slice(args);
        b
    }

    pub fn opaque(bytes: &[u8]) -> Vec<u8> {
        let mut b = (bytes.len() as u32).to_be_bytes().to_vec();
        b.extend_from_slice(bytes);
        b.resize(b.len().next_multiple_of(4), 0);
        b
    }

    /// Sends one call and returns the reply's words after the xid; an error
    /// when the server hangs up.
    pub async fn ask(
        s: &mut (impl AsyncRead + AsyncWrite + Unpin),
        record: &[u8],
    ) -> io::Result<Vec<u32>> {
        s.write_u32(LAST | record.len() as u32).await?;
        s.write_all(record).await?;
        let len = (s.read_u32().await? & !LAST) as usize;
        let mut b = vec![0u8; len];
        s.read_exact(&mut b).await?;
        assert_eq!(b[..4], record[..4], "xid");
        Ok(b[4..]
            .chunks(4)
            .map(|w| u32::from_be_bytes(w.try_into().unwrap()))
            .collect())
    }

    /// MNT `path`: the root handle, or the refusal's status.
    pub async fn mount(
        s: &mut (impl AsyncRead + AsyncWrite + Unpin),
        uid: Option<u32>,
        path: &str,
    ) -> Result<Vec<u8>, u32> {
        let record = call(xid(), MOUNT, MOUNT_MNT, uid, &opaque(path.as_bytes()));
        let r = ask(s, &record).await.unwrap();
        assert_eq!(r[..5], [1, 0, 0, 0, 0], "accepted: {r:?}");
        if r[5] != 0 {
            return Err(r[5]);
        }
        let words = r[6] as usize / 4;
        Ok(r[7..7 + words]
            .iter()
            .flat_map(|w| w.to_be_bytes())
            .collect())
    }

    /// GETATTR: the NFS status, or `None` for an authentication error.
    pub async fn getattr(
        s: &mut (impl AsyncRead + AsyncWrite + Unpin),
        uid: Option<u32>,
        handle: &[u8],
    ) -> Option<u32> {
        let r = ask(s, &call(xid(), NFS, GETATTR, uid, &opaque(handle)))
            .await
            .unwrap();
        if r[..2] == [1, 1] {
            assert_eq!(r[2..], [1, 5], "AUTH_ERROR, AUTH_TOOWEAK");
            return None;
        }
        assert_eq!(r[..5], [1, 0, 0, 0, 0], "accepted: {r:?}");
        Some(r[5])
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{NFS, call, opaque};
    use super::*;

    fn path_in(record: &[u8]) -> String {
        let args = parse(record).unwrap().args;
        let mut x = Xdr {
            bytes: record,
            at: args,
        };
        let path = String::from_utf8(x.opaque().unwrap().to_vec()).unwrap();
        assert_eq!(x.at, record.len(), "padded, and nothing after");
        path
    }

    #[test]
    fn a_mount_call_gets_the_key() {
        for (asked, sent) in [
            ("/", "/KEY/"),
            ("/cua-volume-ab", "/KEY/cua-volume-ab"),
            ("/a/b", "/KEY/a/b"),
        ] {
            let c = call(1, MOUNT, MOUNT_MNT, Some(0), &opaque(asked.as_bytes()));
            let Verdict::Replace(r) = judge(&c, true, "KEY", Some(501)) else {
                panic!("{asked}");
            };
            assert_eq!(path_in(&r), sent);
            // Only part of the call in this fragment.
            assert_eq!(judge(&c, false, "KEY", Some(501)), Verdict::Hangup);
        }
    }

    #[test]
    fn only_the_owner_and_root_pass() {
        let c = |uid| call(5, NFS, testing::GETATTR, uid, &opaque(b"h"));
        let judged = |uid, owner| judge(&c(uid), true, "KEY", owner);
        assert_eq!(judged(Some(501), Some(501)), Verdict::Pass);
        assert_eq!(judged(Some(0), Some(501)), Verdict::Pass);
        assert_eq!(judged(Some(502), Some(501)), Verdict::Deny(5));
        assert_eq!(judged(None, Some(501)), Verdict::Deny(5));
        // A guest's own users are not this machine's.
        assert_eq!(judged(Some(502), None), Verdict::Pass);
        assert_eq!(judged(None, None), Verdict::Pass);
        // A ping needs no credential.
        let ping = call(5, NFS, 0, None, &[]);
        assert_eq!(judge(&ping, true, "KEY", Some(501)), Verdict::Pass);
    }

    #[test]
    fn a_header_that_cannot_be_read_ends_the_connection() {
        let c = call(5, NFS, testing::GETATTR, Some(501), &[]);
        for cut in 0..c.len() {
            assert_eq!(
                judge(&c[..cut], false, "KEY", Some(501)),
                Verdict::Hangup,
                "{cut}"
            );
        }
        // A reply is not a call.
        let mut reply = c.clone();
        reply[7] = 1;
        assert_eq!(judge(&reply, true, "KEY", Some(501)), Verdict::Hangup);
    }

    /// The kernel sends every user's calls on one connection: refusing a
    /// call that came in several fragments must not end it for the others.
    #[tokio::test]
    async fn a_refused_call_in_fragments_leaves_the_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gate = Gate {
            port: listener.local_addr().unwrap().port(),
            mount_key: "KEY".into(),
        };
        let (mut kernel, far) = tokio::io::duplex(1 << 20);
        tokio::spawn(async move { gate.relay(far, Some(501)).await });
        let (mut server, _) = listener.accept().await.unwrap();

        // The first fragment is longer than the header the gate reads, and
        // the later ones look like nothing a call starts with.
        let mut refused = call(7, NFS, testing::GETATTR, Some(502), &[]);
        refused.resize(HEAD + 1000, 0xff);
        let rest = vec![0xffu8; 5000];
        for (part, last) in [(&refused[..], 0), (&rest, 0), (&[], 0), (&rest, LAST)] {
            kernel.write_u32(part.len() as u32 | last).await.unwrap();
            kernel.write_all(part).await.unwrap();
        }
        let mut reply = vec![0u8; denied(7).len()];
        kernel.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, denied(7));

        // The next call goes through, and is the first the server sees.
        let allowed = call(8, NFS, testing::GETATTR, Some(501), &opaque(b"h"));
        kernel.write_u32(LAST | allowed.len() as u32).await.unwrap();
        kernel.write_all(&allowed).await.unwrap();
        assert_eq!(
            server.read_u32().await.unwrap(),
            LAST | allowed.len() as u32
        );
        let mut seen = vec![0u8; allowed.len()];
        server.read_exact(&mut seen).await.unwrap();
        assert_eq!(seen, allowed);
    }

    /// nfsserve gathers a record's fragments in memory: a record that never
    /// ends is cut off, not passed on.
    #[tokio::test]
    async fn a_record_without_end_ends_the_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gate = Gate {
            port: listener.local_addr().unwrap().port(),
            mount_key: "KEY".into(),
        };
        let (mut client, far) = tokio::io::duplex(1 << 20);
        let relay = tokio::spawn(async move { gate.relay(far, None).await });
        let (mut server, _) = listener.accept().await.unwrap();
        let taken = tokio::spawn(async move {
            tokio::io::copy(&mut server, &mut tokio::io::sink())
                .await
                .unwrap_or(0)
        });
        let first = call(7, NFS, testing::GETATTR, None, &[]);
        client.write_u32(first.len() as u32).await.unwrap();
        client.write_all(&first).await.unwrap();
        let part = vec![0u8; 1 << 20];
        let mut sent = 0;
        while sent < 4 * MAX_FRAGMENT {
            if client.write_u32(part.len() as u32).await.is_err()
                || client.write_all(&part).await.is_err()
            {
                break;
            }
            sent += part.len();
        }
        assert!(sent < 4 * MAX_FRAGMENT, "all of it was taken");
        assert!(relay.await.unwrap().is_err());
        assert!(taken.await.unwrap() <= MAX_FRAGMENT as u64 + 1024);
    }
}
