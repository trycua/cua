// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Only the authenticated socket gets the read-only descriptor. No name,
//! process ID or writable descriptor is accepted in a JSON command.

use super::ring::SIZE;
use anyhow::{ensure, Result};
use memmap2::MmapOptions;
use rustix::{fs, net};
use std::io::{self, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, OwnedFd};
use tokio::{io::Interest, net::UnixStream};

pub(super) type Mapping = memmap2::MmapRaw;
pub(super) type ReadHandle = OwnedFd;

#[cfg(target_os = "linux")]
fn seals() -> fs::SealFlags {
    use fs::SealFlags as Seal;
    Seal::GROW | Seal::SHRINK | Seal::FUTURE_WRITE | Seal::SEAL
}

#[cfg(target_os = "linux")]
pub(super) fn create() -> Result<(Mapping, ReadHandle)> {
    use fs::MemfdFlags as Flags;
    use std::os::fd::AsRawFd;
    let fd = fs::memfd_create("cua-frames", Flags::CLOEXEC | Flags::ALLOW_SEALING)?;
    fs::fchmod(&fd, fs::Mode::RUSR | fs::Mode::WUSR)?;
    fs::ftruncate(&fd, SIZE as u64)?;
    let mapping = MmapOptions::new().len(SIZE).map_raw(&fd)?;
    // The existing producer remains writable. Even reopening the fd via
    // procfs cannot resize the object or create another writable mapping.
    fs::fcntl_add_seals(&fd, seals())?;
    let reader = std::fs::File::open(format!("/proc/self/fd/{}", fd.as_raw_fd()))?;
    Ok((mapping, reader.into()))
}

#[cfg(not(target_os = "linux"))]
pub(super) fn create() -> Result<(Mapping, ReadHandle)> {
    use rustix::shm::{self, OFlags as Flags};
    // Darwin limits POSIX shm names to 31 bytes. Unlink before sizing,
    // mapping or writing a single pixel, even when opening the reader fails.
    let name = format!("/cua-{:.24}", uuid::Uuid::new_v4().simple().to_string());
    let fd = shm::open(
        &name,
        Flags::CREATE | Flags::EXCL | Flags::RDWR,
        fs::Mode::RUSR | fs::Mode::WUSR,
    )?;
    let reader = shm::open(&name, Flags::RDONLY, fs::Mode::empty());
    shm::unlink(&name)?;
    let reader = reader?;
    fs::ftruncate(&fd, SIZE as u64)?;
    Ok((MmapOptions::new().len(SIZE).map_raw(&fd)?, reader))
}

pub(super) fn open(fd: &ReadHandle) -> Result<Mapping> {
    let stat = fs::fstat(fd)?;
    ensure!(
        stat.st_size == SIZE as i64 && stat.st_mode & 0o077 == 0,
        "invalid frame mapping (size {}, mode {:o})",
        stat.st_size,
        stat.st_mode
    );
    ensure!(
        (fs::fcntl_getfl(fd)? & fs::OFlags::ACCMODE) == fs::OFlags::RDONLY,
        "writable frame descriptor"
    );
    #[cfg(target_os = "linux")]
    ensure!(
        fs::fcntl_get_seals(fd)?.contains(seals()),
        "unsealed frame mapping"
    );
    Ok(MmapOptions::new().len(SIZE).map_raw_read_only(fd)?)
}

// Keep the marker and the complete acknowledgement in one sendmsg. On
// Linux a byte relay's read stops at the ancillary record. A short read can
// clear edge-triggered readiness even if a separate ACK is already queued.
// A native client still takes only the leading space with recvmsg.
pub(super) async fn send(socket: &UnixStream, handle: &ReadHandle, ack: &[u8]) -> io::Result<()> {
    use net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags};
    socket
        .async_io(Interest::WRITABLE, || {
            let fds = [handle.as_fd()];
            let mut buf = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
            let mut control = SendAncillaryBuffer::new(&mut buf);
            assert!(control.push(SendAncillaryMessage::ScmRights(&fds)));
            #[cfg(target_os = "linux")]
            let flags = SendFlags::NOSIGNAL;
            #[cfg(not(target_os = "linux"))]
            let flags = SendFlags::empty();
            let data = [IoSlice::new(b" "), IoSlice::new(ack)];
            if net::sendmsg(socket, &data, &mut control, flags)? != 1 + ack.len() {
                // A positive short write already transferred the rights.
                // Fail the handshake without sending a second descriptor.
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "short frame mapping acknowledgement",
                ));
            }
            Ok(())
        })
        .await
}

pub(super) async fn receive(socket: &UnixStream) -> io::Result<(u8, Option<ReadHandle>)> {
    use net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags};
    socket
        .async_io(Interest::READABLE, || {
            let mut byte = [0];
            let mut buf = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
            let mut control = RecvAncillaryBuffer::new(&mut buf);
            #[cfg(target_os = "linux")]
            let flags = RecvFlags::CMSG_CLOEXEC;
            #[cfg(not(target_os = "linux"))]
            let flags = RecvFlags::empty();
            let msg = net::recvmsg(
                socket,
                &mut [IoSliceMut::new(&mut byte)],
                &mut control,
                flags,
            )?;
            if msg.bytes == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            if msg.flags.contains(ReturnFlags::CTRUNC) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let mut received = None;
            for msg in control.drain() {
                if let RecvAncillaryMessage::ScmRights(fds) = msg {
                    for fd in fds {
                        #[cfg(not(target_os = "linux"))]
                        rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)?;
                        if byte[0] != b' ' || received.replace(fd).is_some() {
                            return Err(io::ErrorKind::InvalidData.into());
                        }
                    }
                }
            }
            Ok((byte[0], received))
        })
        .await
}
