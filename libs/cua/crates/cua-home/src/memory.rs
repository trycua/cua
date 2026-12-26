// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The host's physical memory and memory pressure, measured once in one place.
//!
//! Lives here, in the crate every host-side layer already depends on (like
//! [`crate::filetable`]), so the VM runtime (`cua-vmm`) and the cluster
//! scheduler (`cua-cluster`) read one coherent snapshot and apply the same
//! pressure rules.

/// How hard the OS is working to find memory.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Pressure {
    #[default]
    Normal = 0,
    /// Compressing or swapping (macOS `warn`; Linux PSI `some` or `full` > 10%
    /// while memory is not scarce; Windows < 15% available).
    Warn = 1,
    /// About to kill processes (macOS `critical`; Linux PSI `full` > 10% while
    /// less than 10% of memory is available; Windows < 7% available).
    Critical = 2,
}

impl Pressure {
    /// `normal`, `warn` or `critical`.
    pub fn as_str(self) -> &'static str {
        match self {
            Pressure::Normal => "normal",
            Pressure::Warn => "warn",
            Pressure::Critical => "critical",
        }
    }

    /// 0, 1 or 2.
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    /// 0, 1 or 2 (the wire form).
    pub fn level(self) -> u32 {
        self as u32
    }
}

impl From<Pressure> for u8 {
    fn from(p: Pressure) -> Self {
        p as u8
    }
}

impl From<Pressure> for u32 {
    fn from(p: Pressure) -> Self {
        p as u32
    }
}

/// The host's memory now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostMemory {
    /// Physical memory (MiB).
    pub total_mb: u64,
    /// What new work can use (MiB): Linux `MemAvailable`; macOS
    /// `kern.memorystatus_level` of physical memory (file cache and idle
    /// memory the kernel can compress count as available; what
    /// `memory_pressure` prints), falling back to `vm_statistics64`; Windows
    /// `ullAvailPhys`.
    pub available_mb: u64,
    /// Compressed memory, in physical MiB (macOS; 0 elsewhere).
    pub compressed_mb: u64,
    pub pressure: Pressure,
}

/// Linux memory pressure from PSI (`/proc/pressure/memory` avg10, percent)
/// and `MemAvailable`. PSI "full" also counts stalls on page-cache refaults:
/// after a big build or copy it passes 10% with most memory still available.
/// That is busy, not about to kill processes, so it is only critical while
/// less than a tenth of memory is available too (and `total_mb > 0`, so a
/// missing or zero total cannot misclassify the host as critical).
pub fn linux_pressure(full: f64, some: f64, available_mb: u64, total_mb: u64) -> Pressure {
    let full_high = full.is_finite() && full > 10.0;
    let some_high = some.is_finite() && some > 10.0;
    let scarce = total_mb > 0 && available_mb.saturating_mul(10) < total_mb;
    if full_high && scarce {
        Pressure::Critical
    } else if full_high || some_high {
        Pressure::Warn
    } else {
        Pressure::Normal
    }
}

/// Windows memory pressure from available and total physical memory (MiB):
/// less than 7% available is `Critical`, less than 15% is `Warn`, and
/// `total_mb == 0` is `Normal` so a missing total does not misclassify.
pub fn windows_pressure(available_mb: u64, total_mb: u64) -> Pressure {
    if total_mb == 0 {
        return Pressure::Normal;
    }
    let avail = u128::from(available_mb) * 100;
    let total = u128::from(total_mb);
    if avail < total * 7 {
        Pressure::Critical
    } else if avail < total * 15 {
        Pressure::Warn
    } else {
        Pressure::Normal
    }
}

/// This host's memory and pressure now, as one snapshot, when the OS says.
pub fn host_memory() -> Option<HostMemory> {
    imp::host_memory()
}

#[cfg(any(target_os = "linux", test))]
fn parse_meminfo_kb(text: &str, key: &str) -> Option<u64> {
    let rest = text.lines().find_map(|l| l.strip_prefix(key))?;
    rest.split_whitespace().next()?.parse().ok()
}

#[cfg(any(target_os = "linux", test))]
fn parse_psi_avg10(text: &str, kind: &str) -> f64 {
    text.lines()
        .find(|l| l.split_whitespace().next() == Some(kind))
        .and_then(|l| l.split_whitespace().find_map(|w| w.strip_prefix("avg10=")))
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(0.0)
}

#[cfg(any(target_os = "linux", test))]
fn parse_linux_memory(meminfo: &str, psi: Option<&str>) -> Option<HostMemory> {
    let total_mb = parse_meminfo_kb(meminfo, "MemTotal:")? / 1024;
    let available_mb = parse_meminfo_kb(meminfo, "MemAvailable:")? / 1024;
    let (full, some) = match psi {
        Some(p) => (parse_psi_avg10(p, "full"), parse_psi_avg10(p, "some")),
        None => (0.0, 0.0),
    };
    Some(HostMemory {
        total_mb,
        available_mb,
        compressed_mb: 0,
        pressure: linux_pressure(full, some, available_mb, total_mb),
    })
}

#[cfg(target_os = "linux")]
mod imp {
    use super::{HostMemory, parse_linux_memory};

    pub fn host_memory() -> Option<HostMemory> {
        let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
        let psi = std::fs::read_to_string("/proc/pressure/memory").ok();
        parse_linux_memory(&meminfo, psi.as_deref())
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::{HostMemory, Pressure};

    unsafe extern "C" {
        // Declared directly because `libc` omits `mach_port_deallocate` on
        // Apple targets; provided by `libSystem` (`<mach/mach_port.h>`).
        pub(super) fn mach_port_deallocate(
            task: libc::mach_port_t,
            name: libc::mach_port_t,
        ) -> libc::c_int;
    }

    /// The classic `vm_statistics64` (what every macOS fills).
    #[repr(C)]
    #[derive(Default)]
    struct VmStats {
        free_count: u32,
        active_count: u32,
        inactive_count: u32,
        wire_count: u32,
        zero_fill_count: u64,
        reactivations: u64,
        pageins: u64,
        pageouts: u64,
        faults: u64,
        cow_faults: u64,
        lookups: u64,
        hits: u64,
        purges: u64,
        purgeable_count: u32,
        speculative_count: u32,
        decompressions: u64,
        compressions: u64,
        swapins: u64,
        swapouts: u64,
        compressor_page_count: u32,
        throttled_count: u32,
        external_page_count: u32,
        internal_page_count: u32,
        total_uncompressed_pages_in_compressor: u64,
    }

    fn sysctl_u64(name: &std::ffi::CStr) -> Option<u64> {
        let mut buf = [0u8; 8];
        let mut len = buf.len();
        // SAFETY: a NUL-terminated name and an out buffer of `len` bytes.
        let r = unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                buf.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if r != 0 {
            return None;
        }
        match len {
            4 => Some(u64::from(u32::from_ne_bytes(buf[..4].try_into().ok()?))),
            8 => Some(u64::from_ne_bytes(buf)),
            _ => None,
        }
    }

    /// `(available_mb, compressed_mb)` from `host_statistics64`.
    fn vm_stats(total: u64) -> Option<(u64, u64)> {
        let mut s = VmStats::default();
        let mut count = (std::mem::size_of::<VmStats>() / std::mem::size_of::<i32>()) as u32;
        // SAFETY: `mach_host_self` has no preconditions and yields a send right
        // that is released with `mach_port_deallocate` when non-null. `s` is a
        // buffer of `count` integers, which `host_statistics64` fills at most.
        #[allow(deprecated)]
        let r = unsafe {
            let host = libc::mach_host_self();
            let r = libc::host_statistics64(
                host,
                libc::HOST_VM_INFO64,
                (&mut s as *mut VmStats).cast(),
                &mut count,
            );
            if host != 0 {
                mach_port_deallocate(libc::mach_task_self(), host);
            }
            r
        };
        if r != 0 {
            return None;
        }
        // SAFETY: sysconf has no preconditions.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
        let app = u64::from(s.internal_page_count).saturating_sub(u64::from(s.purgeable_count));
        let used = (app + u64::from(s.wire_count) + u64::from(s.compressor_page_count))
            .saturating_mul(page);
        let available_mb = total.saturating_sub(used) >> 20;
        let compressed_mb = u64::from(s.compressor_page_count).saturating_mul(page) >> 20;
        Some((available_mb, compressed_mb))
    }

    pub fn host_memory() -> Option<HostMemory> {
        let total = sysctl_u64(c"hw.memsize").filter(|b| *b > 0)?;
        let total_mb = total >> 20;
        let stats = vm_stats(total);
        // The kernel's own figure, the one its pressure levels follow (and
        // `memory_pressure` prints): idle memory it can compress counts as
        // available. Else physical memory less app, wired and compressed.
        let level = sysctl_u64(c"kern.memorystatus_level").filter(|l| *l <= 100);
        let (available_mb, compressed_mb) = match (level, stats) {
            (Some(level), Some((_, compressed_mb))) => (total_mb * level / 100, compressed_mb),
            (Some(level), None) => (total_mb * level / 100, 0),
            (None, Some((available_mb, compressed_mb))) => (available_mb, compressed_mb),
            (None, None) => return None,
        };
        let pressure = match sysctl_u64(c"kern.memorystatus_vm_pressure_level") {
            Some(4) => Pressure::Critical,
            Some(2) => Pressure::Warn,
            _ => Pressure::Normal,
        };
        Some(HostMemory {
            total_mb,
            available_mb,
            compressed_mb,
            pressure,
        })
    }
}

#[cfg(windows)]
mod imp {
    use super::{HostMemory, windows_pressure};
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    pub fn host_memory() -> Option<HostMemory> {
        // SAFETY: a zeroed MEMORYSTATUSEX with dwLength set, as required by
        // GlobalMemoryStatusEx.
        let mut s: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
        s.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        if unsafe { GlobalMemoryStatusEx(&mut s) } == 0 {
            return None;
        }
        let total_mb = s.ullTotalPhys >> 20;
        let available_mb = s.ullAvailPhys >> 20;
        Some(HostMemory {
            total_mb,
            available_mb,
            compressed_mb: 0,
            pressure: windows_pressure(available_mb, total_mb),
        })
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
mod imp {
    use super::HostMemory;

    pub fn host_memory() -> Option<HostMemory> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pressure_numeric_and_text_forms() {
        assert_eq!(Pressure::default(), Pressure::Normal);
        assert!(Pressure::Normal < Pressure::Warn && Pressure::Warn < Pressure::Critical);
        for (p, n, s) in [
            (Pressure::Normal, 0u8, "normal"),
            (Pressure::Warn, 1u8, "warn"),
            (Pressure::Critical, 2u8, "critical"),
        ] {
            assert_eq!(p.as_u8(), n);
            assert_eq!(u8::from(p), n);
            assert_eq!(p.level(), u32::from(n));
            assert_eq!(u32::from(p), u32::from(n));
            assert_eq!(p.as_str(), s);
        }
    }

    #[test]
    fn psi_full_is_critical_only_while_memory_is_scarce() {
        // The CI runner after a build: 6.4 of 7.8 GiB available, full 12%.
        assert_eq!(linux_pressure(12.0, 30.0, 6_550, 7_990), Pressure::Warn);
        assert_eq!(linux_pressure(12.0, 30.0, 700, 7_990), Pressure::Critical);
        // Exactly 10% available is not scarce; just under 10% is.
        assert_eq!(linux_pressure(12.0, 0.0, 800, 8_000), Pressure::Warn);
        assert_eq!(linux_pressure(12.0, 0.0, 799, 8_000), Pressure::Critical);
        // Threshold is strictly greater than 10.0%.
        assert_eq!(linux_pressure(10.0, 10.0, 0, 8_000), Pressure::Normal);
        assert_eq!(linux_pressure(0.0, 11.0, 6_550, 7_990), Pressure::Warn);
        assert_eq!(linux_pressure(1.0, 2.0, 100, 7_990), Pressure::Normal);
    }

    #[test]
    fn linux_pressure_handles_zero_total_overflow_and_non_finite() {
        // Missing/zero total must never force Critical.
        assert_eq!(linux_pressure(50.0, 50.0, 0, 0), Pressure::Warn);
        assert_eq!(linux_pressure(50.0, 50.0, 100, 0), Pressure::Warn);
        assert_eq!(linux_pressure(0.0, 0.0, 0, 0), Pressure::Normal);
        // Huge values do not overflow into scarcity.
        assert_eq!(
            linux_pressure(50.0, 50.0, u64::MAX, u64::MAX),
            Pressure::Warn
        );
        // Non-finite PSI readings do not trigger Warn or Critical.
        assert_eq!(
            linux_pressure(f64::NAN, f64::NAN, 0, 8_000),
            Pressure::Normal
        );
        assert_eq!(
            linux_pressure(f64::INFINITY, f64::NEG_INFINITY, 0, 8_000),
            Pressure::Normal
        );
    }

    #[test]
    fn windows_pressure_follows_available_share() {
        assert_eq!(windows_pressure(8_000, 16_000), Pressure::Normal);
        assert_eq!(windows_pressure(1_900, 16_000), Pressure::Warn);
        assert_eq!(windows_pressure(800, 16_000), Pressure::Critical);
        assert_eq!(windows_pressure(0, 16_000), Pressure::Critical);
        // Exact 7% and 15% boundaries.
        assert_eq!(windows_pressure(1_500, 10_000), Pressure::Normal);
        assert_eq!(windows_pressure(1_499, 10_000), Pressure::Warn);
        assert_eq!(windows_pressure(700, 10_000), Pressure::Warn);
        assert_eq!(windows_pressure(699, 10_000), Pressure::Critical);
        // Zero total stays Normal; huge totals do not overflow.
        assert_eq!(windows_pressure(0, 0), Pressure::Normal);
        assert_eq!(windows_pressure(500, 0), Pressure::Normal);
        assert_eq!(windows_pressure(u64::MAX / 2, u64::MAX), Pressure::Normal);
    }

    #[test]
    fn psi_and_meminfo_parsers_handle_edge_cases() {
        let psi = "\
some avg10=12.50 avg60=3.10 avg300=0.50 total=12345\n\
full avg10=4.25 avg60=1.00 avg300=0.00 total=99\n";
        assert!((parse_psi_avg10(psi, "some") - 12.5).abs() < 1e-12);
        assert!((parse_psi_avg10(psi, "full") - 4.25).abs() < 1e-12);
        assert!(parse_psi_avg10(psi, "other").abs() < 1e-12);
        // Reordered fields.
        assert!((parse_psi_avg10("full total=1 avg10=15.0\n", "full") - 15.0).abs() < 1e-12);
        // Prefix-colliding labels and malformed values do not match.
        let bad = "\
somewhat avg10=99.0\n\
fulltime avg10=99.0\n\
some avg10=notanumber\n\
full avg10=NaN\n";
        assert!(parse_psi_avg10(bad, "some").abs() < 1e-12);
        assert!(parse_psi_avg10(bad, "full").abs() < 1e-12);
        assert!(parse_psi_avg10("full avg10=inf\n", "full").abs() < 1e-12);
        assert!(parse_psi_avg10("full total=0\n", "full").abs() < 1e-12);
        assert!(parse_psi_avg10("", "full").abs() < 1e-12);

        let meminfo = "\
MemTotalFoo:     123 kB\n\
MemTotal:    8181760 kB\n\
MemFree:     1000000 kB\n\
MemAvailable: 6707200 kB\n";
        let m = parse_linux_memory(meminfo, Some("full avg10=20.0 some=0\n")).unwrap();
        assert_eq!(m.total_mb, 8_181_760 / 1024);
        assert_eq!(m.available_mb, 6_707_200 / 1024);
        assert_eq!(m.compressed_mb, 0);
        assert_eq!(m.pressure, Pressure::Warn);
        // Missing PSI file degrades to Normal.
        let no_psi = parse_linux_memory(meminfo, None).unwrap();
        assert_eq!(no_psi.pressure, Pressure::Normal);
        // Missing MemAvailable or non-numeric field returns None.
        assert_eq!(parse_linux_memory("MemTotal: 1024 kB\n", None), None);
        assert_eq!(
            parse_linux_memory("MemTotal: nope\nMemAvailable: 512 kB\n", None),
            None
        );
    }

    #[cfg(target_os = "macos")]
    static HOST_MEMORY_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn host_memory_reads_on_supported_platforms() {
        #[cfg(target_os = "macos")]
        let _guard = HOST_MEMORY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if cfg!(any(target_os = "macos", target_os = "linux", windows)) {
            let m = host_memory().expect("the OS reports its memory");
            assert!(m.total_mb > 0 && m.available_mb <= m.total_mb, "{m:?}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn host_memory_does_not_leak_mach_host_port() {
        const MACH_PORT_RIGHT_SEND: libc::c_uint = 0;
        const KERN_SUCCESS: libc::c_int = 0;
        unsafe extern "C" {
            // Declared directly because `libc` omits `mach_port_get_refs` on
            // Apple targets; provided by `libSystem` (`<mach/mach_port.h>`).
            fn mach_port_get_refs(
                task: libc::mach_port_t,
                name: libc::mach_port_t,
                right: libc::c_uint,
                refs: *mut libc::c_uint,
            ) -> libc::c_int;
        }

        let _guard = HOST_MEMORY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut before: libc::c_uint = 0;
        let mut after: libc::c_uint = 0;
        // SAFETY: `mach_host_self` returns a send right that is released before
        // returning (before any assertions can panic); `before` and `after` are
        // valid aligned out pointers for `mach_port_get_refs`.
        #[allow(deprecated)]
        let (host, kr_before, kr_after, kr_dealloc, all_some) = unsafe {
            let task = libc::mach_task_self();
            let host = libc::mach_host_self();
            if host == 0 {
                (host, -1, -1, -1, false)
            } else {
                let kr_before = mach_port_get_refs(task, host, MACH_PORT_RIGHT_SEND, &mut before);
                let mut ok = true;
                for _ in 0..10 {
                    ok &= host_memory().is_some();
                }
                let kr_after = mach_port_get_refs(task, host, MACH_PORT_RIGHT_SEND, &mut after);
                let kr_dealloc = imp::mach_port_deallocate(task, host);
                (host, kr_before, kr_after, kr_dealloc, ok)
            }
        };
        assert_ne!(host, 0, "mach_host_self returned MACH_PORT_NULL");
        assert_eq!(kr_before, KERN_SUCCESS, "mach_port_get_refs before failed");
        assert_eq!(kr_after, KERN_SUCCESS, "mach_port_get_refs after failed");
        assert_eq!(kr_dealloc, KERN_SUCCESS, "mach_port_deallocate failed");
        assert!(all_some, "host_memory returned None on macOS");
        assert!(before >= 1, "expected at least our own send right");
        assert_eq!(
            after, before,
            "host_memory leaked mach_host_self send rights ({before} -> {after})"
        );
    }
}
