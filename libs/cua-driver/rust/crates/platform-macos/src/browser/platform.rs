// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Where macOS keeps browsers, their profiles and their process facts.

use crate::key_focus_guard::KEY_FOCUS;
use async_trait::async_trait;
use cua_driver_core::browser::platform::BrowserChild;
use cua_driver_core::browser::{
    BrowserClassification, BrowserPlatform, BrowserProcess, BrowserProduct, NativeWindow,
    ProcessFingerprint, Rect,
};
use cua_driver_core::process::ManagedChild;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

/// Chromium activates itself late in its startup.
const LAUNCH_GUARD: Duration = Duration::from_millis(2800);

#[derive(Clone, Default)]
pub struct MacOsBrowserPlatform;

/// Whether an app is a Chromium browser or Electron, by its name and bundle id.
pub(crate) fn is_chromium(name: &str, bundle_id: &str) -> bool {
    BrowserClassification::of(&format!("{name} {bundle_id}"), false, &[]).supports_cdp()
}

fn arguments(pid: i32) -> Option<Vec<String>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut read = |buffer: *mut libc::c_void, size: &mut usize| {
        // SAFETY: `buffer` is null or holds `size` writable bytes.
        unsafe { libc::sysctl(mib.as_mut_ptr(), 3, buffer, size, std::ptr::null_mut(), 0) == 0 }
    };
    let mut size = 0;
    read(std::ptr::null_mut(), &mut size).then_some(())?;
    let mut bytes = vec![0u8; size];
    read(bytes.as_mut_ptr().cast(), &mut size).then_some(())?;
    // argc, the executable path, padding, then the arguments and environment.
    let argc = i32::from_ne_bytes(bytes.get(..4)?.try_into().ok()?);
    let path_end = 4 + bytes[4..size].iter().position(|byte| *byte == 0)?;
    let start = path_end + bytes[path_end..size].iter().position(|byte| *byte != 0)?;
    let args = bytes[start..size].split(|byte| *byte == 0);
    Some(
        args.take(usize::try_from(argc).ok()?)
            .map(|arg| String::from_utf8_lossy(arg).into_owned())
            .collect(),
    )
}

/// The Apple team that signs a product's releases. `None` for a product
/// without one this driver can vouch for: Chromium and Helium come from many
/// builders, and the other vendors' teams are not recorded here.
fn vendor_team(product: BrowserProduct) -> Option<&'static str> {
    match product {
        BrowserProduct::GoogleChrome => Some("EQHXZ8M8AV"),
        BrowserProduct::MicrosoftEdge => Some("UBF8T346G9"),
        BrowserProduct::Brave => Some("KL8N8XSYF4"),
        _ => None,
    }
}

/// Whether macOS vouches that the running process, not just a file at its
/// path, carries a Developer ID signature of `team`.
fn signed_by(pid: i32, team: &str) -> bool {
    use security_framework::os::macos::code_signing::{
        Flags, GuestAttributes, SecCode, SecRequirement,
    };
    let requirement = format!("anchor apple generic and certificate leaf[subject.OU] = \"{team}\"");
    let Ok(requirement) = requirement.parse::<SecRequirement>() else {
        return false;
    };
    let mut process = GuestAttributes::new();
    process.set_pid(pid);
    SecCode::copy_guest_with_attribues(None, &process, Flags::NONE)
        .is_ok_and(|code| code.check_validity(Flags::NONE, &requirement).is_ok())
}

#[async_trait]
impl BrowserPlatform for MacOsBrowserPlatform {
    fn executables(&self) -> Vec<PathBuf> {
        [
            "Google Chrome",
            "Microsoft Edge",
            "Brave Browser",
            "Chromium",
        ]
        .map(|app| format!("/Applications/{app}.app/Contents/MacOS/{app}").into())
        .into()
    }

    fn default_profile(&self, product: BrowserProduct) -> Option<PathBuf> {
        let name = match product {
            BrowserProduct::GoogleChrome => "Google/Chrome",
            BrowserProduct::MicrosoftEdge => "Microsoft Edge",
            BrowserProduct::Chromium => "Chromium",
            BrowserProduct::Brave => "BraveSoftware/Brave-Browser",
            BrowserProduct::Vivaldi => "Vivaldi",
            BrowserProduct::Dia => "Dia/User Data",
            BrowserProduct::Helium => "net.imput.helium",
            _ => return None,
        };
        let home = PathBuf::from(std::env::var_os("HOME")?);
        Some(home.join("Library/Application Support").join(name))
    }

    async fn process(&self, pid: i64) -> Option<BrowserProcess> {
        let target = i32::try_from(pid).ok()?;
        tokio::task::spawn_blocking(move || {
            let args = arguments(target)?;
            // Electron apps ship under their own name and bundle id.
            let electron = super::is_electron(target);
            let name = crate::apps::get_app_name_for_pid(target).unwrap_or_default();
            let bundle_id = crate::apps::bundle_id_for_pid(target).unwrap_or_default();
            let identity = format!("{name} {bundle_id}");
            let classification = BrowserClassification::of(&identity, electron, &args);
            Some(BrowserProcess {
                classification,
                args,
            })
        })
        .await
        .ok()?
    }

    async fn process_fingerprint(&self, pid: i64) -> Option<ProcessFingerprint> {
        let target = i32::try_from(pid).ok()?;
        let (seconds, micros) = crate::ax::enablement::process_start_stamp(target)?;
        Some(ProcessFingerprint {
            pid,
            start_time: Some(seconds * 1_000_000 + micros),
            executable: crate::apps::process_command(target),
        })
    }

    async fn windows(&self, pid: i64) -> Option<Vec<NativeWindow>> {
        let Ok(target_pid) = i32::try_from(pid) else {
            return Some(Vec::new());
        };
        let windows = tokio::task::spawn_blocking(crate::windows::all_descriptions)
            .await
            .unwrap_or_default();
        let windows = windows
            .into_iter()
            // Untitled surfaces are popovers and shadows, not browser windows.
            .filter(|window| {
                window.pid == target_pid && window.layer == 0 && !window.title.trim().is_empty()
            })
            .map(|window| NativeWindow {
                id: window.window_id.into(),
                title: window.title,
                bounds: Rect {
                    x: window.bounds.x,
                    y: window.bounds.y,
                    width: window.bounds.width,
                    height: window.bounds.height,
                },
            });
        Some(windows.collect())
    }

    async fn listening_ports(&self, pid: i64) -> Vec<u16> {
        // Fail closed: a listener that cannot be read is not a DevTools port.
        let listeners = tokio::task::spawn_blocking(move || super::listeners::tcp_listeners(pid))
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
        let mut ports: Vec<u16> = listeners
            .into_iter()
            .filter(|addr| {
                addr.ip() == IpAddr::V4(Ipv4Addr::LOCALHOST)
                    || addr.ip() == IpAddr::V6(Ipv6Addr::LOCALHOST)
            })
            .map(|addr| addr.port())
            .collect();
        ports.sort_unstable();
        ports.dedup();
        ports
    }

    fn launch(&self, mut command: Command) -> std::io::Result<Box<dyn BrowserChild>> {
        let prior = KEY_FOCUS.prior();
        let watch = cua_driver_core::desktop_state::UndoWatch::arm();
        let child = ManagedChild::builder()
            .kill_with_owner()
            .reap_on_drop()
            .spawn(&mut command)?;
        let pid = child.id() as i32;
        let lease = prior.and_then(|prior| {
            let origin = "browser_prepare.isolated";
            KEY_FOCUS.suppress(Some(pid), None, prior, origin, watch)
        });
        if lease.is_some() {
            std::thread::spawn(move || {
                std::thread::sleep(LAUNCH_GUARD);
                drop(lease);
            });
        }
        Ok(Box::new(child))
    }

    async fn vendor_signed(&self, pid: i64, product: BrowserProduct) -> bool {
        let Some(team) = vendor_team(product) else {
            return true;
        };
        let Ok(pid) = i32::try_from(pid) else {
            return false;
        };
        tokio::task::spawn_blocking(move || signed_by(pid, team))
            .await
            .unwrap_or(false)
    }

    /// Chrome activates itself to show its prompt when a connection opens.
    fn prompt_activates(&self, pid: i64) -> bool {
        crate::apps::frontmost_pid().map(i64::from) != Some(pid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_come_from_the_process_itself() {
        let mut child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let args = arguments(child.id() as i32);
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(args.unwrap(), ["/bin/sleep", "30"]);
        assert_eq!(arguments(-1), None);
    }

    /// This test binary is not Chrome, whatever it is called.
    #[tokio::test]
    async fn a_process_without_the_vendor_signature_is_refused() {
        let own = i64::from(std::process::id());
        let platform = MacOsBrowserPlatform;
        for product in [
            BrowserProduct::GoogleChrome,
            BrowserProduct::MicrosoftEdge,
            BrowserProduct::Brave,
        ] {
            assert!(!platform.vendor_signed(own, product).await, "{product:?}");
            assert!(!platform.vendor_signed(i64::MAX, product).await);
        }
        assert!(platform.vendor_signed(own, BrowserProduct::Chromium).await);
    }

    #[test]
    fn chromium_apps_are_known_by_name_and_bundle_id() {
        assert!(is_chromium("Google Chrome", "com.google.Chrome"));
        assert!(is_chromium("Dia", "company.thebrowser.dia"));
        assert!(!is_chromium("Dia", "org.gnome.dia"));
        assert!(!is_chromium("Safari", "com.apple.Safari"));
    }

    #[tokio::test]
    async fn a_process_owns_only_its_loopback_listeners() {
        use std::net::{TcpListener, TcpStream};
        let v4 = TcpListener::bind("127.0.0.1:0").unwrap();
        let v6 = TcpListener::bind("[::1]:0").unwrap();
        let any4 = TcpListener::bind("0.0.0.0:0").unwrap();
        let any6 = TcpListener::bind("[::]:0").unwrap();
        let _connected = TcpStream::connect(v4.local_addr().unwrap()).unwrap();
        let port = |listener: &TcpListener| listener.local_addr().unwrap().port();
        let pid = i64::from(std::process::id());
        let ports = MacOsBrowserPlatform.listening_ports(pid).await;
        assert!(ports.contains(&port(&v4)), "{ports:?}");
        assert!(ports.contains(&port(&v6)), "{ports:?}");
        assert!(!ports.contains(&port(&any4)), "{ports:?}");
        assert!(!ports.contains(&port(&any6)), "{ports:?}");
        let connected = _connected.local_addr().unwrap().port();
        assert!(!ports.contains(&connected), "{ports:?}");
        assert!(ports.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(MacOsBrowserPlatform.listening_ports(0).await.is_empty());
    }

    #[tokio::test]
    async fn a_fingerprint_names_this_process_instance() {
        let pid = i64::from(std::process::id());
        let first = MacOsBrowserPlatform.process_fingerprint(pid).await.unwrap();
        assert!(first.matches(&MacOsBrowserPlatform.process_fingerprint(pid).await.unwrap()));
    }

    #[tokio::test]
    async fn out_of_range_pid_returns_empty_window_list() {
        assert!(MacOsBrowserPlatform
            .windows(i64::from(i32::MAX) + 1)
            .await
            .is_some_and(|windows| windows.is_empty()));
        assert!(MacOsBrowserPlatform
            .windows(i64::from(i32::MIN) - 1)
            .await
            .is_some_and(|windows| windows.is_empty()));
    }
}
