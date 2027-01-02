// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `struct kinfo_proc`, which `KERN_PROC_PID` returns for any process.
//! `proc_pidinfo` refuses other users' processes, and the session leader of a
//! Terminal.app window is root's `login`.

/// sizeof(struct kinfo_proc) and field offsets in <sys/sysctl.h>, the same on
/// arm64 and x86_64. libc does not define the struct.
const SIZE: usize = 648;
const P_STARTTIME_SEC: usize = 0;
const P_STARTTIME_USEC: usize = 8;
const P_SIGCATCH: usize = 236;
const E_TDEV: usize = 572;

/// `NODEV`: the process has no controlling terminal.
const NO_DEVICE: u32 = u32::MAX;

pub(crate) struct Kinfo([u8; SIZE]);

impl Kinfo {
    /// `None` when there is no such process or it cannot be read.
    pub(crate) fn read(pid: i32) -> Option<Self> {
        let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid];
        let mut info = [0_u8; SIZE];
        let mut size = SIZE;
        // SAFETY: `info` holds `size` writable bytes, on a stack MIB of length 4.
        let status = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                4,
                info.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        (status == 0 && size == SIZE).then_some(Self(info))
    }

    fn field<const N: usize>(&self, offset: usize) -> [u8; N] {
        std::array::from_fn(|index| self.0[offset + index])
    }

    /// Whether the process has a handler for `signal`.
    pub(crate) fn catches(&self, signal: libc::c_int) -> bool {
        u32::from_ne_bytes(self.field(P_SIGCATCH)) & (1 << (signal - 1)) != 0
    }

    /// When the process started, in microseconds since the Unix epoch.
    fn started(&self) -> Option<u64> {
        let seconds = i64::from_ne_bytes(self.field(P_STARTTIME_SEC));
        let micros = i32::from_ne_bytes(self.field(P_STARTTIME_USEC));
        u64::try_from(seconds)
            .ok()?
            .checked_mul(1_000_000)?
            .checked_add(u64::try_from(micros).ok()?)
    }

    fn terminal(&self) -> Option<u32> {
        let device = u32::from_ne_bytes(self.field(E_TDEV));
        (device != 0 && device != NO_DEVICE).then_some(device)
    }
}

/// The device of a process's controlling terminal, and when the process
/// started. `None` when it has no controlling terminal.
pub fn terminal_and_start(pid: i32) -> Option<(u32, u64)> {
    let info = Kinfo::read(pid)?;
    Some((info.terminal()?, info.started()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_start_time_matches_proc_pidinfo() {
        let pid = std::process::id() as i32;
        let (seconds, micros) = crate::ax::enablement::process_start_stamp(pid).unwrap();
        let info = Kinfo::read(pid).unwrap();
        assert_eq!(info.started(), Some(seconds * 1_000_000 + micros));
    }

    #[test]
    fn another_users_process_is_readable_and_launchd_has_no_terminal() {
        let launchd = Kinfo::read(1).expect("launchd is root's");
        assert!(launchd.started().is_some());
        assert_eq!(launchd.terminal(), None);
        assert_eq!(terminal_and_start(1), None);
        assert!(Kinfo::read(i32::MAX).is_none());
    }
}
