use super::testing::Qcow2;
use super::*;

fn dir() -> (tempfile::TempDir, PathBuf) {
    let d = tempfile::tempdir().unwrap();
    let p = std::fs::canonicalize(d.path()).unwrap();
    (d, p)
}

fn admit(bytes: &[u8]) -> Result<AdmittedDisk> {
    let (_d, p) = dir();
    let disk = p.join("disk.img");
    std::fs::write(&disk, bytes).unwrap();
    AdmittedDisk::admit(&disk)
}

#[track_caller]
fn assert_refused(what: &str, got: Result<AdmittedDisk>) -> String {
    match got {
        Err(VmmError::Refused(why)) => why,
        other => panic!("{what}: {other:?}"),
    }
}

#[test]
fn self_contained_qcow2_and_raw_disks_are_admitted() {
    let v3 = Qcow2::default();
    let v2 = Qcow2 {
        version: 2,
        extensions: vec![],
        ..Qcow2::default()
    };
    // Dirty, zstd and extended L2 change nothing about which files are read.
    let features = Qcow2 {
        incompatible: 1 | 1 << 3 | 1 << 4,
        ..Qcow2::default()
    };
    for q in [v3, v2, features] {
        assert_eq!(admit(&q.bytes()).unwrap().format(), DiskFormat::Qcow2);
    }

    let mut gpt = vec![0u8; 1 << 20];
    gpt[510..512].copy_from_slice(&[0x55, 0xaa]);
    gpt[512..520].copy_from_slice(b"EFI PART");
    for raw in [
        vec![0u8; 4096],
        gpt,
        b"short".to_vec(),
        b"# notes\n".to_vec(),
    ] {
        assert_eq!(admit(&raw).unwrap().format(), DiskFormat::Raw);
    }
}

#[test]
fn every_backing_file_is_refused() {
    for name in [
        "/etc/passwd",
        "../../../../etc/passwd",
        "base.qcow2",
        "json:{\"driver\":\"file\",\"filename\":\"/etc/passwd\"}",
        "nbd://127.0.0.1:10809/x",
        "fat:rw:/",
    ] {
        for format in ["raw", "qcow2"] {
            let why = assert_refused(name, admit(&Qcow2::overlay(name, format).bytes()));
            assert!(why.contains("backing file"), "{why}");
        }
        let v2 = Qcow2 {
            version: 2,
            extensions: vec![],
            ..Qcow2::overlay(name, "raw")
        };
        assert_refused(name, admit(&v2.bytes()));
    }
    // Half a reference: an offset without a length, and the reverse.
    for at in [15, 19] {
        let mut b = Qcow2::default().bytes();
        b[at] = 200;
        assert_refused("half a reference", admit(&b));
    }
    // A backing format alone.
    let q = Qcow2 {
        extensions: vec![(EXT_BACKING_FORMAT, b"raw".to_vec())],
        ..Qcow2::default()
    };
    assert_refused("backing format", admit(&q.bytes()));
}

#[test]
fn external_data_files_and_encryption_are_refused() {
    let data = b"/etc/passwd".to_vec();
    let named = |kind| Qcow2 {
        // Behind another extension: the whole list is read.
        extensions: vec![(0x6803_f857, vec![0; 48]), (kind, data.clone())],
        ..Qcow2::default()
    };
    let bit = Qcow2 {
        incompatible: INCOMPAT_DATA_FILE,
        ..Qcow2::default()
    };
    let raw_bit = Qcow2 {
        autoclear: AUTOCLEAR_RAW_DATA_FILE,
        ..Qcow2::default()
    };
    for q in [bit, raw_bit, named(EXT_DATA_FILE)] {
        let why = assert_refused("data file", admit(&q.bytes()));
        assert!(why.contains("external data file"), "{why}");
    }
    assert_refused("crypto header", admit(&named(EXT_CRYPTO).bytes()));
    for crypt in [1, 2, 9] {
        let q = Qcow2 {
            crypt,
            ..Qcow2::default()
        };
        assert_refused("encrypted", admit(&q.bytes()));
    }
}

#[test]
fn malformed_qcow2_headers_are_refused() {
    let q = Qcow2::default;
    let long_ext = {
        let mut b = q().bytes();
        b[116..120].copy_from_slice(&u32::MAX.to_be_bytes());
        b
    };
    // The backing file name 4 bytes after an extension of 4 bytes: its
    // padding would end behind the start of the name.
    let padded_past_the_end = {
        let mut b = Qcow2 {
            extensions: vec![(0x6803_f857, vec![0; 4])],
            ..Qcow2::overlay("base", "raw")
        }
        .bytes();
        b[8..16].copy_from_slice(&124u64.to_be_bytes());
        b[124..128].copy_from_slice(b"base");
        b
    };
    let why = parse_qcow2(&padded_past_the_end, 1 << 16).unwrap_err();
    assert!(why.contains("extensions are malformed"), "{why}");
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("version 1", Qcow2 { version: 1, ..q() }.bytes()),
        ("version 4", Qcow2 { version: 4, ..q() }.bytes()),
        ("no size", Qcow2 { size: 0, ..q() }.bytes()),
        (
            "huge",
            Qcow2 {
                size: u64::MAX,
                ..q()
            }
            .bytes(),
        ),
        (
            "tiny clusters",
            Qcow2 {
                cluster_bits: 8,
                ..q()
            }
            .bytes(),
        ),
        (
            "huge clusters",
            Qcow2 {
                cluster_bits: 63,
                ..q()
            }
            .bytes(),
        ),
        (
            "unknown feature",
            Qcow2 {
                incompatible: 1 << 5,
                ..q()
            }
            .bytes(),
        ),
        (
            "short header",
            Qcow2 {
                header_length: 72,
                ..q()
            }
            .bytes(),
        ),
        (
            "header past its cluster",
            Qcow2 {
                header_length: (1 << 16) + 8,
                ..q()
            }
            .bytes(),
        ),
        (
            "huge header",
            Qcow2 {
                header_length: u32::MAX,
                ..q()
            }
            .bytes(),
        ),
        (
            "unaligned header",
            Qcow2 {
                header_length: 108,
                ..q()
            }
            .bytes(),
        ),
        ("overflowing extension", long_ext),
    ];
    for (what, bytes) in cases {
        assert_refused(what, admit(&bytes));
    }
    // Cut anywhere before the end of the extensions.
    let whole = q().bytes();
    for n in 4..176 {
        assert_refused("truncated", admit(&whole[..n]));
    }
}

/// No bytes make the parser panic (sizes and offsets are all untrusted).
#[test]
fn arbitrary_headers_never_panic() {
    use proptest::prelude::*;
    proptest!(|(mut b in proptest::collection::vec(any::<u8>(), 0..700),
                version in 0u8..5, bits in 0u8..24)| {
        if b.len() > 24 {
            b[..8].copy_from_slice(&[b'Q', b'F', b'I', 0xfb, 0, 0, 0, version]);
            b[20..24].copy_from_slice(&[0, 0, 0, bits]);
        }
        if let Ok(cluster) = cluster_size(&b) {
            let _ = parse_qcow2(&b[..b.len().min(cluster)], cluster);
        }
        let _ = other_format(&b, &b);
    });
}

#[test]
fn other_disk_formats_are_refused_not_taken_for_raw() {
    let at = |off: usize, magic: &[u8]| {
        let mut b = vec![0u8; 8192];
        b[off..off + magic.len()].copy_from_slice(magic);
        b
    };
    let extent = "RW 2048 FLAT \"/etc/passwd\" 0\n";
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("VMDK", at(0, b"KDMV")),
        ("VMDK", at(0, b"COWD")),
        (
            "VMDK",
            format!("# Disk DescriptorFile\nversion=1\n{extent}").into_bytes(),
        ),
        (
            "VMDK",
            format!("#x\r\n\r\n  \nversion=1\n{extent}").into_bytes(),
        ),
        ("VMDK", format!("version = 3\n{extent}").into_bytes()),
        (
            "VMDK",
            format!("\u{feff}# Disk DescriptorFile\nversion=1\n{extent}").into_bytes(),
        ),
        (
            "VMDK",
            format!("\u{feff}\r\nversion=1\n{extent}").into_bytes(),
        ),
        ("VMDK", format!("#x\rversion=1\r{extent}").into_bytes()),
        ("VHD", at(0, b"conectix")),
        ("VHD", at(8192 - 512, b"conectix")),
        ("VHD", at(8192 - 511, b"conectix")),
        ("VHDX", at(0, b"vhdxfile")),
        ("VDI", at(0, b"<<< Oracle VM VirtualBox Disk Image >>>\n")),
        ("VDI", at(64, &0xbeda_107f_u32.to_le_bytes())),
        ("QED", at(0, b"QED\0")),
        ("QCOW version 1", at(0, b"QFI\xfb\0\0\0\x01")),
        ("Bochs", at(0, b"Bochs Virtual HD Image")),
        ("Parallels", at(0, b"WithoutFreeSpace")),
        ("Parallels", at(0, b"WithouFreSpacExt")),
        ("cloop", at(0, b"#!/bin/sh\n#V2.0 Format\nmodprobe cloop")),
        ("DMG", at(8192 - 512, b"koly")),
        ("LUKS", at(0, b"LUKS\xba\xbe")),
        ("block device", b"json:{\"driver\":\"nbd\"}".to_vec()),
        ("block device", b"nbd://127.0.0.1/x".to_vec()),
    ];
    for (name, bytes) in cases {
        let why = assert_refused(name, admit(&bytes));
        assert!(why.contains(name), "{name}: {why}");
    }
    assert_refused("empty", admit(b""));
}

/// The verdict on an image comes from its header alone. The backing file
/// here is a FIFO without a writer: opening it to read would block.
#[cfg(unix)]
#[test]
fn a_file_an_image_names_is_never_opened() {
    let (_d, p) = dir();
    let fifo = p.join("canary");
    let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    // SAFETY: a NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    // A writer's non-blocking open succeeds only once a reader is there.
    let unread = || {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo)
            .is_err_and(|e| e.raw_os_error() == Some(libc::ENXIO))
    };
    let missing = p.join("not-there");
    let (tx, rx) = std::sync::mpsc::channel();
    let (disk, f) = (p.join("disk.qcow2"), fifo.clone());
    std::thread::spawn(move || {
        for target in [&f, &missing] {
            Qcow2::overlay(target.display(), "raw").write(&disk);
            tx.send(AdmittedDisk::admit(&disk)).unwrap();
        }
        // Nor does an image that is itself a FIFO block.
        tx.send(AdmittedDisk::admit(&f)).unwrap();
    });
    for what in ["fifo", "missing", "the image itself"] {
        let got = rx
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("admission blocked on a file it must not open");
        assert_refused(what, got);
        assert!(unread(), "{what}");
    }
}

#[test]
fn an_iso_is_only_ever_raw() {
    let (_d, p) = dir();
    let iso = p.join("x.iso");
    std::fs::write(&iso, vec![0u8; 4096]).unwrap();
    AdmittedDisk::admit_iso(&iso).unwrap();
    Qcow2::default().write(&iso);
    assert_refused("qcow2", AdmittedDisk::admit_iso(&iso));
}

#[cfg(feature = "qemu")]
mod chains {
    use super::*;

    struct Env {
        _d: tempfile::TempDir,
        root: PathBuf,
        out: PathBuf,
    }

    fn env() -> Env {
        let (d, p) = dir();
        let (root, out) = (p.join("qemu"), p.join("elsewhere"));
        for x in [
            &root,
            &out,
            &root.join("_imported/a"),
            &root.join("_imported/b"),
        ] {
            std::fs::create_dir_all(x).unwrap();
        }
        Env { _d: d, root, out }
    }

    impl Env {
        fn chain(&self, disk: &Path) -> Result<Vec<AdmittedDisk>> {
            managed_chain(
                disk,
                &ManagedDirs {
                    root: &self.root,
                    imported: &self.root.join("_imported"),
                    within: None,
                },
            )
        }
        fn overlay(&self, name: &str, on: &Path, format: &str) -> PathBuf {
            let p = self.root.join(name);
            Qcow2::overlay(on.display(), format).write(&p);
            p
        }
    }

    #[test]
    fn overlays_in_the_state_root_are_followed_to_their_image() {
        let e = env();
        let base = e.out.join("base.qcow2");
        Qcow2::default().write(&base);
        let mid = e.overlay("mid", &base, "qcow2");
        let top = e.overlay("top", &mid, "qcow2");
        let got = e.chain(&top).unwrap();
        let paths: Vec<_> = got.iter().map(|d| d.path().to_path_buf()).collect();
        assert_eq!(paths, [top, mid, base.clone()]);

        let raw = e.out.join("base.raw");
        std::fs::write(&raw, vec![0u8; 512]).unwrap();
        let got = e.chain(&e.overlay("r", &raw, "raw")).unwrap();
        assert_eq!(got[1].format(), DiskFormat::Raw);
        assert_eq!(e.chain(&base).unwrap().len(), 1);
    }

    #[test]
    fn a_chain_cua_did_not_make_is_refused() {
        let e = env();
        let secret = e.out.join("secret");
        std::fs::write(&secret, b"the host's own").unwrap();
        // An image that has a backing file itself.
        let evil = e.out.join("evil.qcow2");
        Qcow2::overlay(secret.display(), "raw").write(&evil);
        let bad = |what: &str, p: &Path| match e.chain(p) {
            Err(VmmError::Refused(_)) => {}
            other => panic!("{what}: {other:?}"),
        };
        bad("evil", &evil);
        bad("on evil", &e.overlay("a", &evil, "qcow2"));
        // Relative, or no file at all.
        bad(
            "relative",
            &e.overlay("b", Path::new("../elsewhere/secret"), "raw"),
        );
        bad("json", &e.overlay("c", Path::new("json:{}"), "raw"));
        // The recorded format is not the file's, or missing (QEMU would
        // probe it).
        bad("format", &e.overlay("d", &secret, "vmdk"));
        let unnamed = e.root.join("e");
        Qcow2 {
            extensions: vec![],
            ..Qcow2::overlay(secret.display(), "raw")
        }
        .write(&unnamed);
        bad("no format", &unnamed);
        // A loop.
        let (x, y) = (e.root.join("x"), e.root.join("y"));
        Qcow2::overlay(y.display(), "qcow2").write(&x);
        Qcow2::overlay(x.display(), "qcow2").write(&y);
        bad("loop", &x);
    }

    #[test]
    fn a_copied_disk_is_backed_by_its_own_copy_only() {
        let e = env();
        let secret = e.root.join("guest-token");
        std::fs::write(&secret, b"another VM's").unwrap();
        let a = e.root.join("_imported/a/base");
        Qcow2::default().write(&a);
        e.chain(&e.overlay("_imported/a/ok", &a, "qcow2")).unwrap();
        for (on, format) in [(&secret, "raw"), (&a, "qcow2")] {
            let got = e.chain(&e.overlay("_imported/b/top", on, format));
            assert!(matches!(got, Err(VmmError::Refused(_))), "{got:?}");
        }
        // A fork of it, outside, may use it.
        e.chain(&e.overlay("fork", &a, "qcow2")).unwrap();
    }
}
