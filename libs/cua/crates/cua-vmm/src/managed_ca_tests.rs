use super::*;

// Throwaway test certificates (their keys are not kept): two CAs, an expired
// one, and a server certificate the first one signed.
const CA_ONE: &str = "\
-----BEGIN CERTIFICATE-----
MIIBfzCCASSgAwIBAgIUJnZZuD5N1MN7X8+Kgko0aY0FSlMwCgYIKoZIzj0EAwIw
HDEaMBgGA1UEAwwRVGVzdCBQcm94eSBDQSBvbmUwIBcNMjYxMjI3MDgzNTMzWhgP
MjEyNjEyMDMwODM1MzNaMBwxGjAYBgNVBAMMEVRlc3QgUHJveHkgQ0Egb25lMFkw
EwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEXkVGLVUnsiuxl/rHn8kDlNvC4BGMF5q6
IbQz5EAQK9sCcz56gupj++++WzpiwhExrThq7EDXKDfB3DJueAJcB6NCMEAwHQYD
VR0OBBYEFO23ETcuELOYrMEQt0uIg5FfS6ITMA8GA1UdEwEB/wQFMAMBAf8wDgYD
VR0PAQH/BAQDAgIEMAoGCCqGSM49BAMCA0kAMEYCIQCFRDBSjb3rsypurNhOuqP4
lXMYrah3tK3Me7S1ytBj9wIhAPGCoVcu3xU8M+DJ/cTdfEBy7yG2z+96YA1MaB6w
l6WB
-----END CERTIFICATE-----
";
const CA_TWO: &str = "\
-----BEGIN CERTIFICATE-----
MIIBfjCCASSgAwIBAgIUOzki9z+RMebSZak6F2JmSUaRrtUwCgYIKoZIzj0EAwIw
HDEaMBgGA1UEAwwRVGVzdCBQcm94eSBDQSB0d28wIBcNMjYxMjI3MDgzNTMzWhgP
MjEyNjEyMDMwODM1MzNaMBwxGjAYBgNVBAMMEVRlc3QgUHJveHkgQ0EgdHdvMFkw
EwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAErILS9vaax8zVvXco0BsvHPLN4JXE9OeK
9XWhoDdbTuIgjrI/W6mpOCl9ivrQjCLJvCX43I+u1XHM/AkIDvGq8qNCMEAwHQYD
VR0OBBYEFBea6buqDpDX9lahFFiJUVhgdkOjMA8GA1UdEwEB/wQFMAMBAf8wDgYD
VR0PAQH/BAQDAgIEMAoGCCqGSM49BAMCA0gAMEUCIFpoWoR8A6eKGjN0MQziq8k9
68/fATAZ7CWZJMRXSp5VAiEAp5vxkc6AUar4cbPKLE/95WtSE1wkJq8dkb5h0dIJ
MYg=
-----END CERTIFICATE-----
";
/// Valid in 2020 only.
const CA_EXPIRED: &str = "\
-----BEGIN CERTIFICATE-----
MIIBezCCASKgAwIBAgIUBjTpYSXb2FYYiTfLdtq6FFoRLJ0wCgYIKoZIzj0EAwIw
HDEaMBgGA1UEAwwRVGVzdCBQcm94eSBDQSBvbGQwHhcNMjAwMTAxMDAwMDAwWhcN
MjEwMTAxMDAwMDAwWjAcMRowGAYDVQQDDBFUZXN0IFByb3h5IENBIG9sZDBZMBMG
ByqGSM49AgEGCCqGSM49AwEHA0IABPVkACgEu5iupRnq/KbfGb084WYe7IMNKor3
oquAsOfMomDTvpKlhMqG9A0+VxKQhH1eEzyquYUGOx5KuyzGym6jQjBAMB0GA1Ud
DgQWBBQDomSpndlr9CE7EPcg6rBN4Tv1bjAPBgNVHRMBAf8EBTADAQH/MA4GA1Ud
DwEB/wQEAwICBDAKBggqhkjOPQQDAgNHADBEAiAL2eYQDPc1n128g6u1Ipbt2vzA
7LIemDxDy1a159DGSwIgWTBaSYGwBcm+p02YVjSmkB44NEYyYT/ah2uXR2zexf0=
-----END CERTIFICATE-----
";
const LEAF: &str = "\
-----BEGIN CERTIFICATE-----
MIIBhzCCAS2gAwIBAgIUEgMWFvYI5j/oKcikcs62sljXqlkwCgYIKoZIzj0EAwIw
HDEaMBgGA1UEAwwRVGVzdCBQcm94eSBDQSBvbmUwIBcNMjYxMjI3MDgzNTMzWhgP
MjEyNjEyMDMwODM1MzNaMCAxHjAcBgNVBAMMFXJlZ2lzdHJ5LmV4YW1wbGUudGVz
dDBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IABI2TzMKsquR2XzGgttFflU4cLEW7
4/4LEpwyx49tpUty5xlAXEQ6x9BELelkCdbN0rIicUD0bMLDbzYKCd9VncmjRzBF
MAwGA1UdEwEB/wQCMAAwEwYDVR0lBAwwCgYIKwYBBQUHAwEwIAYDVR0RBBkwF4IV
cmVnaXN0cnkuZXhhbXBsZS50ZXN0MAoGCCqGSM49BAMCA0gAMEUCIQCmZy6YzQMV
f8lgN8RWZAr16Uy9MJqjYP9jqOHdpO3giwIgUat88f7sVkuJaeZc0ElbRzwERVWX
GUDHYhYYtl3+C9A=
-----END CERTIFICATE-----
";

fn der(pem: &str) -> Vec<u8> {
    pem_certificates(pem).pop().expect("one certificate")
}

fn cas(pems: &[&str]) -> HostCas {
    HostCas::new(pems.iter().map(|p| der(p)))
}

/// An exported trust settings list: `(fingerprint, trustSettings)`, where
/// `None` leaves the key out.
fn settings(entries: &[(&str, Option<&str>)]) -> Vec<u8> {
    let list: String = entries
        .iter()
        .map(|(k, rules)| {
            let rules = rules
                .map(|r| format!("<key>trustSettings</key><array>{r}</array>"))
                .unwrap_or_default();
            format!("<key>{k}</key><dict><key>serialNumber</key><data>AA==</data>{rules}</dict>")
        })
        .collect();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><plist version=\"1.0\"><dict>\
         <key>trustList</key><dict>{list}</dict><key>trustVersion</key><integer>1</integer>\
         </dict></plist>"
    )
    .into_bytes()
}

const TLS: &str = "<key>kSecTrustSettingsPolicy</key><data>KoZIhvdjZAED</data>\
                   <key>kSecTrustSettingsPolicyName</key><string>sslServer</string>";
const SMIME: &str = "<key>kSecTrustSettingsPolicy</key><data>KoZIhvdjZAEI</data>";

fn rule(keys: &str, result: u32) -> String {
    format!("<dict>{keys}<key>kSecTrustSettingsResult</key><integer>{result}</integer></dict>")
}

fn one(rules: Option<&str>) -> Trust {
    read_trust_settings(&settings(&[("AB", rules)])).unwrap()["AB"]
}

#[test]
fn trust_settings_are_read_as_macos_means_them() {
    // Always Trust: no settings, an empty list, or a rule without a policy.
    assert_eq!(one(None), Trust::Trusted);
    assert_eq!(one(Some("")), Trust::Trusted);
    assert_eq!(one(Some("<dict></dict>")), Trust::Trusted);
    assert_eq!(one(Some(&rule("", 1))), Trust::Trusted);
    // For TLS, as a root or like one.
    assert_eq!(one(Some(&rule(TLS, 1))), Trust::Trusted);
    assert_eq!(one(Some(&rule(TLS, 2))), Trust::Trusted);
    // Nothing said, or trusted for something else only.
    assert_eq!(one(Some(&rule(TLS, 4))), Trust::Unstated);
    assert_eq!(one(Some(&rule(SMIME, 1))), Trust::Unstated);
    // Limits the VM cannot keep: one host name, one app.
    for limit in ["PolicyString", "Application", "KeyUsage", "SomethingNew"] {
        let keys = format!("{TLS}<key>kSecTrustSettings{limit}</key><string>x</string>");
        assert_eq!(one(Some(&rule(&keys, 1))), Trust::Unstated, "{limit}");
    }
}

#[test]
fn a_denied_certificate_is_never_trusted() {
    assert_eq!(one(Some(&rule("", 3))), Trust::Denied);
    // Denied for TLS after being trusted, or for anything at all.
    let both = format!("{}{}", rule(TLS, 1), rule(TLS, 3));
    assert_eq!(one(Some(&both)), Trust::Denied);
    let other = format!("{}{}", rule(SMIME, 3), rule(TLS, 1));
    assert_eq!(one(Some(&other)), Trust::Denied);
    // What cannot be understood counts as denied.
    assert_eq!(one(Some(&rule("", 9))), Trust::Denied);
    assert_eq!(one(Some("<string>x</string>")), Trust::Denied);

    // A denial in one domain wins over trust in the other, either way round.
    let (a, b) = (fingerprint(&der(CA_ONE)), fingerprint(&der(CA_TWO)));
    let yes = read_trust_settings(&settings(&[(&a, None), (&b, None)])).unwrap();
    let no = read_trust_settings(&settings(&[(&a, Some(&rule("", 3)))])).unwrap();
    let listing = format!("{CA_ONE}{CA_TWO}");
    for domains in [[yes.clone(), no.clone()], [no, yes]] {
        let wanted = trusted(&domains);
        assert_eq!(wanted, BTreeSet::from([b.clone()]));
        assert_eq!(select(&listing, &wanted), cas(&[CA_TWO]));
    }
}

#[test]
fn unreadable_trust_settings_are_an_error_not_an_empty_list() {
    assert!(read_trust_settings(b"").is_err());
    assert!(read_trust_settings(b"not a property list").is_err());
    assert!(read_trust_settings(b"<plist version=\"1.0\"><dict/></plist>").is_err());
    assert!(read_trust_settings(&settings(&[])).unwrap().is_empty());
}

#[test]
fn only_trusted_ca_certificates_are_selected() {
    let listing = format!("{CA_ONE}{LEAF}{CA_TWO}");
    // In the keychain is not trusted.
    assert!(select(&listing, &BTreeSet::new()).is_empty());
    // A trusted server certificate is not a CA.
    let wanted = BTreeSet::from([fingerprint(&der(CA_ONE)), fingerprint(&der(LEAF))]);
    assert_eq!(select(&listing, &wanted), cas(&[CA_ONE]));
    // Neither is an expired CA of use, however trusted.
    let listing = format!("{CA_EXPIRED}{CA_ONE}");
    let wanted = [CA_EXPIRED, CA_ONE].map(|c| fingerprint(&der(c))).into();
    assert_eq!(pem_certificates(&listing).len(), 2);
    assert_eq!(select(&listing, &wanted), cas(&[CA_ONE]));
    // The key macOS uses (`openssl x509 -fingerprint -sha1`).
    assert_eq!(
        fingerprint(&der(CA_ONE)),
        "4B9B0B8AF69724FBE60FF7A645A95EF7B7A5060D"
    );
}

#[test]
fn only_whole_valid_certificate_blocks_are_read() {
    let noisy = format!("keychain: \"x\"\n{CA_ONE}junk $(reboot)\n{CA_TWO}");
    assert_eq!(pem_certificates(&noisy).len(), 2);
    let body = CA_ONE
        .strip_prefix(PEM_BEGIN)
        .and_then(|r| r.trim_end().strip_suffix(PEM_END))
        .unwrap();
    let block = |b: &str| format!("{PEM_BEGIN}{b}{PEM_END}\n");
    assert_eq!(pem_certificates(&block(body)).len(), 1);
    for bad in [
        // Shell text or a header inside, cut off, or not a certificate.
        block(&format!("{body}$(reboot)\n")),
        block(&format!("\nProc-Type: 4,ENCRYPTED{body}")),
        block(&body[..body.len() / 2]),
        block("\naGVsbG8=\n"),
        block("\n"),
        format!("{PEM_BEGIN}{body}"),
        format!("{body}{PEM_END}\n"),
        CA_ONE.replace("CERTIFICATE", "PRIVATE KEY"),
        block(&format!("\n{}\n", "A".repeat(MAX_CERT_BYTES * 2))),
    ] {
        assert!(pem_certificates(&bad).is_empty(), "{bad:.200}");
    }
    // Bytes after the certificate.
    let mut long = der(CA_ONE);
    long.push(0);
    assert!(pem_certificates(&to_pem(&long)).is_empty());
    // A block that never ends does not swallow the next one.
    assert_eq!(
        pem_certificates(&format!("{PEM_BEGIN}\nAAAA\n{CA_TWO}")),
        vec![der(CA_TWO)]
    );
}

#[test]
fn the_same_certificates_have_the_same_id_and_payload() {
    let a = cas(&[CA_ONE, CA_TWO]);
    let b = cas(&[CA_TWO, CA_ONE, CA_TWO]);
    assert_eq!(a, b);
    assert_eq!(a.id(), b.id());
    assert_eq!(a.payload(), b.payload());
    assert_ne!(a.id(), cas(&[CA_ONE]).id());
    assert_ne!(HostCas::default().id(), PENDING);

    let payload = String::from_utf8(a.payload()).unwrap();
    let (count, pems) = payload.split_once('\n').unwrap();
    assert_eq!(count, "2");
    assert_eq!(pems.len(), CA_ONE.len() + CA_TWO.len());
    assert!(pems.contains(CA_ONE) && pems.contains(CA_TWO));

    let many = HostCas::new((0..=MAX_CERTS).map(|n| n.to_be_bytes().to_vec()));
    assert_eq!(many.0.len(), MAX_CERTS);
}

#[test]
fn the_vm_is_asked_only_when_something_changed() {
    let none = HostCas::default();
    let some = cas(&[CA_ONE]);
    // No CA of its own and none before: never, even after a failed pull.
    assert!(!needed(None, &none, false));
    assert!(!needed(None, &none, true));
    assert!(needed(None, &some, false));
    // It has exactly these: only when a pull failed all the same.
    assert!(!needed(Some(&some.id()), &some, false));
    assert!(needed(Some(&some.id()), &some, true));
    assert!(needed(Some(&some.id()), &cas(&[CA_TWO]), false));
    // The last one was removed here: the VM must forget it too, once.
    assert!(needed(Some(&some.id()), &none, false));
    assert!(!needed(Some(&none.id()), &none, true));
    // Not finished last time.
    assert!(needed(Some(PENDING), &some, false));
    assert!(needed(Some(PENDING), &none, false));
}

/// [`GUEST_SCRIPT`] run by this machine's `sh` over a temporary directory,
/// with stand-ins for the VM's own commands that log what they are asked.
#[cfg(unix)]
struct Guest(tempfile::TempDir);

#[cfg(unix)]
impl Guest {
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let log = dir.path().join("log");
        for (name, body) in [
            ("flock", String::new()),
            // `is-active` is only asked, so not logged.
            (
                "systemctl",
                format!(
                    "if [ \"$1\" = is-active ]; then [ ! -e '{0}/docker-down' ]; exit; fi\n\
                     echo \"$@\" >> '{0}/log'\n\
                     [ \"$1\" != reset-failed ] || exit 1",
                    dir.path().display()
                ),
            ),
            (
                "update-ca-certificates",
                format!("echo bundle >> '{}'", log.display()),
            ),
            (
                "docker",
                format!(
                    "[ ! -e '{0}/docker-fails' ] || exit 1\n\
                     cat '{0}/containers' 2>/dev/null; :",
                    dir.path().display()
                ),
            ),
        ] {
            let file = bin.join(name);
            std::fs::write(&file, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        Self(dir)
    }

    fn run(&self, payload: &[u8]) -> (bool, String) {
        use std::io::Write as _;
        use std::process::Stdio;
        let root = self.0.path().display().to_string();
        let script = GUEST_SCRIPT
            .replace("/usr/local/share", &format!("{root}/share"))
            .replace("/var/lib", &format!("{root}/lib"));
        let mut child = std::process::Command::new("sh")
            .args(["-c", &script])
            .env("PATH", format!("{root}/bin:/usr/bin:/bin"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child.stdin.take().unwrap().write_all(payload);
        let out = child.wait_with_output().unwrap();
        let said = String::from_utf8(out.stdout).unwrap().trim().to_string();
        (out.status.success(), said)
    }

    fn containers(&self, running: &str) {
        std::fs::write(self.0.path().join("containers"), running).unwrap();
    }

    /// What was asked of the VM's commands since the last call.
    fn log(&self) -> String {
        let file = self.0.path().join("log");
        let said = std::fs::read_to_string(&file).unwrap_or_default();
        std::fs::write(&file, "").unwrap();
        said
    }

    /// The installed certificates' files, in order, with their text.
    fn installed(&self) -> Vec<(String, String)> {
        let dir = self.0.path().join("share/ca-certificates");
        let mut all: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .map(|p| {
                (
                    p.file_name().unwrap().to_string_lossy().into_owned(),
                    std::fs::read_to_string(&p).unwrap(),
                )
            })
            .collect();
        all.sort();
        all
    }
}

#[cfg(unix)]
const RESTARTED: &str =
    "bundle\nreset-failed containerd docker docker.socket\nrestart containerd docker\n";

#[cfg(unix)]
#[test]
fn the_vm_gets_exactly_the_certificates_and_restarts_once() {
    let vm = Guest::new();
    let two = cas(&[CA_ONE, CA_TWO]);
    assert_eq!(vm.run(&two.payload()), (true, "restarted".into()));
    assert_eq!(vm.log(), RESTARTED);
    let files = vm.installed();
    assert_eq!(files.len(), 2);
    assert_eq!(files[0].0, "cua-host-001.crt");
    assert_eq!(files[1].0, "cua-host-002.crt");
    let text: String = files.into_iter().map(|(_, t)| t).collect();
    assert_eq!(format!("2\n{text}").into_bytes(), two.payload());

    // The same again changes and restarts nothing.
    assert_eq!(vm.run(&two.payload()), (true, "unchanged".into()));
    assert_eq!(vm.log(), "");

    // One the Mac no longer trusts goes; a file that is not cua's stays.
    let own = vm.0.path().join("share/ca-certificates/own.crt");
    std::fs::write(own, "own").unwrap();
    let one = cas(&[CA_ONE]);
    assert_eq!(vm.run(&one.payload()), (true, "restarted".into()));
    assert_eq!(
        vm.installed(),
        [
            ("cua-host-001.crt".into(), CA_ONE.into()),
            ("own.crt".into(), "own".into())
        ]
    );
    assert_eq!(
        vm.run(&HostCas::default().payload()),
        (true, "restarted".into())
    );
    assert_eq!(vm.installed(), [("own.crt".into(), "own".into())]);
    // No staging directory is left behind.
    let left = std::fs::read_dir(vm.0.path().join("share"))
        .unwrap()
        .count();
    assert_eq!(left, 1);
}

#[cfg(unix)]
#[test]
fn running_containers_put_the_restart_off_until_they_stop() {
    let vm = Guest::new();
    let one = cas(&[CA_ONE]);
    vm.containers("0123456789ab");
    assert_eq!(vm.run(&one.payload()), (true, "deferred".into()));
    assert_eq!(vm.log(), "bundle\n");
    assert_eq!(vm.installed().len(), 1);
    // The files are the same now, and the restart is still owed.
    vm.containers("");
    assert_eq!(vm.run(&one.payload()), (true, "restarted".into()));
    assert_eq!(vm.log(), RESTARTED);
    assert_eq!(vm.run(&one.payload()), (true, "unchanged".into()));
}

/// Not knowing whether containers run must not end in a restart.
#[cfg(unix)]
#[test]
fn a_failing_docker_ps_never_restarts_docker() {
    let vm = Guest::new();
    let one = cas(&[CA_ONE]);
    let fails = vm.0.path().join("docker-fails");
    std::fs::write(&fails, "").unwrap();
    assert_eq!(vm.run(&one.payload()), (false, String::new()));
    assert_eq!(vm.log(), "bundle\n");
    // The restart is still owed, and done once Docker answers.
    std::fs::remove_file(&fails).unwrap();
    assert_eq!(vm.run(&one.payload()), (true, "restarted".into()));
    assert_eq!(vm.log(), RESTARTED);
}

/// A Docker that is down runs nothing and is not asked.
#[cfg(unix)]
#[test]
fn a_stopped_docker_is_started_with_the_certificates() {
    let vm = Guest::new();
    for f in ["docker-down", "docker-fails"] {
        std::fs::write(vm.0.path().join(f), "").unwrap();
    }
    let one = cas(&[CA_ONE]);
    assert_eq!(vm.run(&one.payload()), (true, "restarted".into()));
    assert_eq!(vm.log(), RESTARTED);
}

#[cfg(unix)]
#[test]
fn a_cut_off_transfer_changes_nothing() {
    let vm = Guest::new();
    let one = cas(&[CA_ONE]);
    vm.run(&one.payload());
    vm.log();
    let whole = cas(&[CA_ONE, CA_TWO]).payload();
    for cut in [0, 2, whole.len() / 2, whole.len() - 30] {
        assert!(!vm.run(&whole[..cut]).0, "cut at {cut}");
        assert_eq!(vm.log(), "");
        assert_eq!(vm.installed(), [("cua-host-001.crt".into(), CA_ONE.into())]);
    }
}

/// What reaches the VM is plain PEM text, whatever the keychain held.
#[test]
fn the_payload_has_no_shell_text() {
    let payload = String::from_utf8(cas(&[CA_ONE]).payload()).unwrap();
    let plain = |c: char| c.is_ascii_alphanumeric() || "+/=- \n".contains(c);
    assert!(payload.chars().all(plain), "{payload}");
}

/// For the opt-in VM test in `managed`: a CA and a server certificate
/// it signed.
#[cfg(all(feature = "container", feature = "lume", target_os = "macos"))]
pub(crate) fn sample() -> (HostCas, &'static str) {
    (cas(&[CA_ONE]), LEAF)
}
