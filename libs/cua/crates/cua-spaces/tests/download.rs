//! Downloads out of a Space onto this host, against the in-process spacesd
//! mock: a guest's file names never choose where on the host they land.

use cua_spaces::{Space, Spaces};
use cua_spacesd_client::pb;
use cua_spacesd_client::testing::{MockAuth, MockServer};
use std::path::{Path, PathBuf};

struct World {
    srv: MockServer,
    /// Holds `out/` (the download folder) and anything that escaped it.
    host: tempfile::TempDir,
    _home: tempfile::TempDir,
    space: Space,
}

impl World {
    async fn new(os: pb::OsFamily) -> World {
        let srv = MockServer::start(MockAuth::default()).await;
        *srv.state.os.lock().unwrap() = Some(Some(pb::OperatingSystem {
            family: os as i32,
            ..Default::default()
        }));
        let home = tempfile::tempdir().unwrap();
        let spaces = Spaces::builder().home(home.path()).build();
        let info = spaces
            .add(
                &format!("http://{}", srv.addr),
                None,
                Some("cua-e2e-download".into()),
            )
            .await
            .unwrap();
        let space = spaces.space(&info.id).await.unwrap();
        World {
            srv,
            host: tempfile::tempdir().unwrap(),
            _home: home,
            space,
        }
    }

    fn out(&self) -> PathBuf {
        self.host.path().join("out")
    }
}

/// Every file under `dir`.
fn files(dir: &Path) -> Vec<PathBuf> {
    let mut found = vec![];
    for e in std::fs::read_dir(dir).into_iter().flatten() {
        let p = e.unwrap().path();
        if p.is_dir() {
            found.extend(files(&p));
        } else {
            found.push(p);
        }
    }
    found.sort();
    found
}

const HOSTILE: &[&str] = &[
    r"..\..\Startup\x.bat",
    r"..\..\AppData\Roaming\Startup\x.bat",
    r"C:\evil.txt",
    "C:evil.txt",
    r"\\server\share\x",
    r"sub\x",
    "CON",
    "NUL.txt",
    "COM1",
    "lpt9.log",
    "..",
    ".",
    "nul\0byte",
    "note.txt:stream",
    "trailing.",
    "trailing ",
];

#[tokio::test]
async fn a_folder_with_a_hostile_name_is_refused_before_any_file_lands() {
    for name in HOSTILE {
        for path in [format!("/w/proj/{name}"), format!("/w/proj/sub/{name}/f")] {
            let w = World::new(pb::OsFamily::Linux).await;
            w.srv.state.put_file("/w/proj/a.txt", b"ok".to_vec());
            w.srv.state.put_file(&path, b"evil".to_vec());
            let e = w.space.download("/w/proj", &w.out()).await.unwrap_err();
            assert_eq!(e.tag(), "invalid_argument", "{path:?}: {e}");
            assert!(e.to_string().contains("not safe"), "{path:?}: {e}");
            assert_eq!(files(w.host.path()), Vec::<PathBuf>::new(), "{path:?}");
        }
    }
}

#[tokio::test]
async fn a_single_file_with_a_hostile_name_is_refused() {
    let w = World::new(pb::OsFamily::Linux).await;
    for name in HOSTILE {
        let path = format!("/w/{name}");
        w.srv.state.put_file(&path, b"evil".to_vec());
        let e = w.space.download(&path, &w.out()).await.unwrap_err();
        assert_eq!(e.tag(), "invalid_argument", "{path:?}: {e}");
    }
    assert_eq!(files(w.host.path()), Vec::<PathBuf>::new());
}

#[tokio::test]
async fn ordinary_folders_arrive_whole_and_replace_nothing() {
    let w = World::new(pb::OsFamily::Linux).await;
    for (p, body) in [
        ("/w/proj/a.txt", "a"),
        ("/w/proj/.env", "e"),
        ("/w/proj/src/deep/b c.rs", "b"),
    ] {
        w.srv.state.put_file(p, body.into());
    }
    let mine = w.out().join("proj");
    std::fs::create_dir_all(&mine).unwrap();
    std::fs::write(mine.join("a.txt"), b"mine").unwrap();
    let r = w.space.download("/w/proj", &w.out()).await.unwrap();
    let root = w.out().join("proj (1)");
    assert_eq!(Path::new(&r.dest), root);
    assert_eq!((r.files, r.bytes), (3, 3));
    assert_eq!(
        files(&root),
        [
            root.join(".env"),
            root.join("a.txt"),
            root.join("src").join("deep").join("b c.rs"),
        ]
    );
    assert_eq!(std::fs::read(mine.join("a.txt")).unwrap(), b"mine");

    for want in ["a.txt", "a (1).txt"] {
        let r = w.space.download("/w/proj/a.txt", &w.out()).await.unwrap();
        assert_eq!(Path::new(&r.dest), w.out().join(want));
        assert_eq!(std::fs::read(&r.dest).unwrap(), b"a");
    }
}

#[tokio::test]
async fn a_windows_guests_separators_become_host_folders() {
    let w = World::new(pb::OsFamily::Windows).await;
    // The mock keeps `/` paths, which Windows accepts too.
    w.srv.state.put_file("C:/w/proj/sub/a.txt", b"a".to_vec());
    w.srv.state.put_file(r"C:/w/proj/sub\b.txt", b"b".to_vec());
    let r = w.space.download("C:/w/proj", &w.out()).await.unwrap();
    let sub = Path::new(&r.dest).join("sub");
    assert_eq!(files(&sub), [sub.join("a.txt"), sub.join("b.txt")]);
    w.srv.state.put_file(r"C:/w/proj/..\..\x", b"x".to_vec());
    let e = w.space.download("C:/w/proj", &w.out()).await.unwrap_err();
    assert_eq!(e.tag(), "invalid_argument", "{e}");
}

#[tokio::test]
async fn the_root_folder_arrives_with_its_files() {
    let w = World::new(pb::OsFamily::Linux).await;
    w.srv.state.put_file("/a.txt", b"a".to_vec());
    w.srv.state.put_file("/sub/b.txt", b"b".to_vec());
    let r = w.space.download("/", &w.out()).await.unwrap();
    let root = Path::new(&r.dest);
    assert_eq!(root, w.out().join("root"));
    assert_eq!(files(root), [root.join("a.txt"), root.join("sub/b.txt")]);
    assert_eq!((r.files, r.bytes), (2, 2));
}
