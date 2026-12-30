use super::*;
use std::sync::atomic::AtomicUsize;

/// A `w` x `h` opaque PNG.
fn png(w: u32, h: u32) -> Vec<u8> {
    let img = image::RgbaImage::from_pixel(w, h, image::Rgba([200, 60, 20, 255]));
    let mut out = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut out, image::ImageFormat::Png)
        .unwrap();
    out.into_inner()
}

fn dims(bytes: &[u8]) -> (u32, u32) {
    use image::GenericImageView;
    image::load_from_memory(bytes).unwrap().dimensions()
}

fn cache(dir: &Path, config: Config) -> IconCache {
    IconCache::new(Some(dir.to_path_buf()), config)
}

fn key(app: &str) -> IconKey {
    IconKey::new("guest-linux:sha256:abc", app, "")
}

#[test]
fn keys_are_stable_app_identities() {
    assert_eq!(key("org.xfce.Terminal"), key(" ORG.xfce.terminal "));
    assert_ne!(
        key("firefox"),
        IconKey::new("guest-linux:sha256:def", "firefox", "")
    );
    assert_ne!(
        IconKey::new("host-macos", "com.apple.Safari", "18.0"),
        IconKey::new("host-macos", "com.apple.Safari", "18.1")
    );
    assert_eq!(key("a").stem().len(), 32);
}

#[test]
fn pngs_normalize_to_1x_and_2x_squares() {
    let icon = normalize(&png(256, 128)).unwrap();
    assert_eq!(icon.content_type, "image/png");
    assert_eq!(dims(&icon.bytes), (SIZE_2X, SIZE_2X));
    assert_eq!(dims(&icon.bytes_1x), (SIZE_1X, SIZE_1X));
    assert_eq!(icon.for_size(32), icon.bytes_1x.as_slice());
    assert_eq!(icon.for_size(64), icon.bytes.as_slice());
    let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>";
    let icon = normalize(svg).unwrap();
    assert_eq!(
        (icon.content_type, icon.bytes.as_slice()),
        ("image/svg+xml", &svg[..])
    );
    assert_eq!(normalize(b"/* XPM */"), None);
    assert_eq!(normalize(b""), None);
}

#[tokio::test]
async fn miss_then_memory_hit_then_disk_hit() {
    let dir = tempfile::tempdir().unwrap();
    let c = cache(dir.path(), Config::default());
    assert_eq!(c.lookup(&key("xterm")), Lookup::Miss);
    let got = c
        .get_or_fetch(&key("xterm"), || async { Ok::<_, ()>(Some(png(48, 48))) })
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(c.lookup(&key("xterm")), Lookup::Hit(i) if *i == *got));
    // A new process: memory empty, the disk answers.
    c.clear_memory();
    assert!(matches!(c.lookup(&key("xterm")), Lookup::Hit(i) if *i == *got));
    let s = c.stats();
    assert_eq!((s.fetch_calls, s.memory_hits, s.disk_hits), (1, 1, 1));
}

#[tokio::test]
async fn concurrent_requests_share_one_fetch() {
    let c = Arc::new(IconCache::new(None, Config::default()));
    let calls = Arc::new(AtomicUsize::new(0));
    let mut tasks = Vec::new();
    for _ in 0..16 {
        let (c, calls) = (c.clone(), calls.clone());
        tasks.push(tokio::spawn(async move {
            c.get_or_fetch(&key("firefox"), || async {
                calls.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(50)).await;
                Ok::<_, ()>(Some(png(64, 64)))
            })
            .await
            .unwrap()
        }));
    }
    for t in tasks {
        assert!(t.await.unwrap().is_some());
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_batch_fetches_every_miss_in_one_call() {
    let c = IconCache::new(None, Config::default());
    c.put(&key("cached"), Some(&png(64, 64)));
    let keys: Vec<IconKey> = ["cached", "a", "b", "c"].iter().map(|k| key(k)).collect();
    let seen = Mutex::new(Vec::new());
    let got = c
        .get_or_fetch_many(&keys, |idx| {
            seen.lock().unwrap().extend(idx.clone());
            async move { Ok::<_, ()>(idx.iter().map(|&i| (i != 2).then(|| png(16, 16))).collect()) }
        })
        .await
        .unwrap();
    assert_eq!(*seen.lock().unwrap(), vec![1, 2, 3]);
    assert_eq!(
        got.iter().map(Option::is_some).collect::<Vec<_>>(),
        [true, true, false, true]
    );
    assert_eq!(c.stats().fetch_calls, 1);
}

#[tokio::test]
async fn negatives_expire_and_failures_are_not_remembered() {
    let c = IconCache::new(
        None,
        Config {
            negative_ttl: Duration::from_millis(80),
            ..Config::default()
        },
    );
    assert!(
        c.get_or_fetch(&key("xcalc"), || async { Ok::<_, ()>(None) })
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(c.lookup(&key("xcalc")), Lookup::Negative);
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(c.lookup(&key("xcalc")), Lookup::Miss);
    // With a disk, a new process honors a recent negative too.
    let dir = tempfile::tempdir().unwrap();
    let d = cache(dir.path(), Config::default());
    d.put(&key("xeyes"), None);
    d.clear_memory();
    assert_eq!(d.lookup(&key("xeyes")), Lookup::Negative);
    // A later icon replaces the negative.
    d.put(&key("xeyes"), Some(&png(16, 16)));
    d.clear_memory();
    assert!(matches!(d.lookup(&key("xeyes")), Lookup::Hit(_)));
    // A failed round trip is returned, and the next ask fetches again.
    let err = c
        .get_or_fetch(&key("thunar"), || async {
            Err::<Option<Vec<u8>>, _>("down")
        })
        .await;
    assert_eq!(err, Err("down"));
    assert_eq!(c.lookup(&key("thunar")), Lookup::Miss);
}

#[tokio::test]
async fn memory_and_disk_evict_the_least_recently_used() {
    let dir = tempfile::tempdir().unwrap();
    let one = normalize(&png(64, 64)).unwrap();
    let per_entry = (one.bytes.len() + one.bytes_1x.len()) as u64;
    let c = cache(
        dir.path(),
        Config {
            memory_entries: 2,
            disk_bytes: per_entry * 2,
            ..Config::default()
        },
    );
    for (i, app) in ["a", "b", "c"].iter().enumerate() {
        c.put(&key(app), Some(&png(64, 64)));
        if i == 1 {
            // Touch "a" so "b" is the oldest in memory.
            assert!(matches!(c.lookup(&key("a")), Lookup::Hit(_)));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(c.memory.lock().unwrap().entries.len(), 2);
    let files = std::fs::read_dir(dir.path()).unwrap().count();
    assert!(
        files <= 4,
        "disk kept {files} files over a two-entry budget"
    );
    // The newest entry survived on disk.
    c.clear_memory();
    assert!(matches!(c.lookup(&key("c")), Lookup::Hit(_)));
}

#[test]
fn tests_never_write_the_real_cua_home() {
    // A test process pointed at the real ~/.cua writes nothing there.
    let Some(real) = cua_home::real_cua_home() else {
        return;
    };
    let dir = real.join("cache").join("icons-guard-probe");
    let c = IconCache::new(Some(dir.clone()), Config::default());
    c.put(&key("probe"), Some(&png(8, 8)));
    assert!(
        !dir.exists(),
        "the test guard let a test write {}",
        dir.display()
    );
}

#[test]
fn previews_are_reused_briefly_and_errors_are_not_kept() {
    let t = Thumbnails::new(Duration::from_millis(80), 2);
    let calls = std::cell::Cell::new(0);
    let capture = || {
        calls.set(calls.get() + 1);
        Ok::<_, ()>(Some(vec![1, 2, 3]))
    };
    assert!(t.get_or_capture("w:1", capture).unwrap().is_some());
    assert!(t.get_or_capture("w:1", capture).unwrap().is_some());
    assert_eq!(calls.get(), 1);
    std::thread::sleep(Duration::from_millis(100));
    assert!(t.get_or_capture("w:1", capture).unwrap().is_some());
    assert_eq!(calls.get(), 2, "a stale preview is captured again");
    assert_eq!(
        t.get_or_capture("w:2", || Err::<Option<Vec<u8>>, _>("denied")),
        Err("denied")
    );
    assert!(t.get("w:2").is_none());
    // Capacity: the oldest goes.
    t.put("a", Some(vec![1]));
    t.put("b", Some(vec![2]));
    t.put("c", Some(vec![3]));
    assert!(t.get("a").is_none() && t.get("c").is_some());
}

/// The guest picks a preview's bytes: many large ones do not add up.
#[test]
fn previews_stay_within_a_memory_budget() {
    const MB: usize = 1024 * 1024;
    let t = Thumbnails::new(Duration::from_secs(60), 128);
    let held = |t: &Thumbnails| -> usize {
        let entries = t.entries.lock().unwrap();
        entries.values().flat_map(|(_, v)| v).map(|b| b.len()).sum()
    };
    for i in 0..10 {
        let got = t.put(&format!("w:{i}"), Some(vec![0; 8 * MB])).unwrap();
        assert_eq!(got.len(), 8 * MB);
        assert!(held(&t) <= 32 * MB, "{} bytes held", held(&t));
    }
    assert!(t.get("w:9").is_some() && t.get("w:0").is_none());
    // One past the whole budget is shown, not kept, and evicts nothing.
    let before = held(&t);
    assert_eq!(t.put("big", Some(vec![0; 33 * MB])).unwrap().len(), 33 * MB);
    assert!(t.get("big").is_none());
    assert_eq!(held(&t), before);
}

#[test]
fn preview_keys_count_towards_the_memory_budget() {
    let t = Thumbnails::new(Duration::from_secs(60), 128);
    // A guest picks its window ids; these windows even gave no picture.
    for i in 0..64 {
        t.put(&format!("{i}{}", "w".repeat(1024 * 1024)), None);
    }
    let kept: usize = t.entries.lock().unwrap().keys().map(String::len).sum();
    assert!(kept <= MAX_PREVIEW_BYTES, "{kept} bytes of keys");
    assert!(kept > 0);
}

#[test]
fn a_key_does_not_hold_the_name_a_guest_gave_its_app() {
    // No heap memory behind a key, so the entry limits bound memory.
    assert!(!std::mem::needs_drop::<IconKey>());
    let long = "\u{e9}".repeat(1024 * 1024);
    assert_ne!(key(&long), key(&format!("{long}x")));
    let cache = IconCache::new(None, Config::default());
    cache.put(&key(&long), None);
    assert_eq!(cache.lookup(&key(&long)), Lookup::Negative);
    assert_eq!(cache.lookup(&key("other")), Lookup::Miss);
}

/// What a window showed does not stay in memory once it is stale.
#[test]
fn an_expired_preview_is_dropped_by_the_next_lookup() {
    let t = Thumbnails::new(Duration::from_millis(20), 8);
    t.put("w:1", Some(vec![1]));
    std::thread::sleep(Duration::from_millis(40));
    assert!(t.get("w:2").is_none());
    assert!(t.entries.lock().unwrap().is_empty());
}

/// An app that changes its icon's form has one icon, in a new process too.
#[test]
fn a_new_icon_replaces_the_old_one_of_another_form() {
    let dir = tempfile::tempdir().unwrap();
    let c = IconCache::new(Some(dir.path().join("icons")), Config::default());
    let svg = br#"<svg xmlns="http://www.w3.org/2000/svg"/>"#;
    let form = |c: &IconCache| match c.lookup(&key("a")) {
        Lookup::Hit(icon) => icon.content_type,
        other => panic!("{other:?}"),
    };
    c.put(&key("a"), Some(&png(8, 8)));
    c.put(&key("a"), Some(svg));
    c.clear_memory();
    assert_eq!(form(&c), "image/svg+xml");
    c.put(&key("a"), Some(&png(8, 8)));
    c.clear_memory();
    assert_eq!(form(&c), "image/png");
    assert_eq!(std::fs::read_dir(c.dir().unwrap()).unwrap().count(), 2);
}

/// A request dropped while it was fetching (a closed picker, a timeout) must
/// not leave its icon "in flight" for good.
#[tokio::test]
async fn a_cancelled_fetch_does_not_block_the_icon_for_good() {
    let c = IconCache::new(None, Config::default());
    let cancelled = tokio::time::timeout(
        Duration::from_millis(20),
        c.get_or_fetch(&key("firefox"), || async {
            std::future::pending::<Result<Option<Vec<u8>>, ()>>().await
        }),
    )
    .await;
    assert!(cancelled.is_err());
    let again = c
        .get_or_fetch(&key("firefox"), || async { Ok::<_, ()>(Some(png(8, 8))) })
        .await
        .unwrap();
    assert!(again.is_some(), "the icon was never fetched again");
}

/// Many writers of one icon: none fails, no reader sees half a file, and no
/// temp file is left behind.
#[test]
fn concurrent_writes_of_one_icon_never_collide() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("icon.png");
    std::thread::scope(|s| {
        for t in 0..8u8 {
            let path = &path;
            s.spawn(move || {
                for _ in 0..100 {
                    write_atomic(path, &vec![t; 64 * 1024]).unwrap();
                    let got = std::fs::read(path).unwrap();
                    assert_eq!(got.len(), 64 * 1024);
                    assert!(got.iter().all(|b| *b == got[0]), "a torn write");
                }
            });
        }
    });
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

/// A planted symlink never makes the cache write to, empty or serve a file
/// outside it.
#[cfg(unix)]
#[test]
fn planted_symlinks_are_neither_written_through_nor_read() {
    let outside = tempfile::tempdir().unwrap();
    let victim = outside.path().join("victim");
    let secret = png(64, 64);
    std::fs::write(&victim, &secret).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let c = cache(dir.path(), Config::default());

    let none = c.negative_path(&key("gone")).unwrap();
    std::os::unix::fs::symlink(&victim, &none).unwrap();
    c.put(&key("gone"), None);
    assert_eq!(std::fs::read(&victim).unwrap(), secret, "emptied");

    let (png2, _, _) = c.paths(&key("linked")).unwrap();
    std::os::unix::fs::symlink(&victim, &png2).unwrap();
    assert_eq!(c.lookup(&key("linked")), Lookup::Miss);
}

/// The guest picks the image: one that claims a huge canvas is refused
/// before it is decoded.
#[test]
fn a_huge_canvas_is_refused() {
    let img = image::GrayImage::new(MAX_SOURCE_SIDE + 1, 1);
    let mut out = Cursor::new(Vec::new());
    image::DynamicImage::ImageLuma8(img)
        .write_to(&mut out, image::ImageFormat::Png)
        .unwrap();
    assert_eq!(normalize(&out.into_inner()), None);
    assert!(normalize(&png(1024, 1024)).is_some());
}

/// SVGs are kept as they came, so memory is bounded in bytes too.
#[test]
fn memory_is_bounded_in_bytes() {
    let c = IconCache::new(None, Config::default());
    for i in 0..20 {
        let mut svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\">".to_vec();
        svg.resize(MAX_SOURCE_BYTES, b' ');
        assert!(c.put(&key(&format!("app-{i}")), Some(&svg)).is_some());
    }
    let held: usize = c
        .memory
        .lock()
        .unwrap()
        .entries
        .values()
        .map(|(icon, _)| icon.bytes.len())
        .sum();
    assert!(held <= 32 * 1024 * 1024, "{held} bytes held");
}

/// "No icon" files are empty, so the byte budget never evicts them: expired
/// ones are swept.
#[test]
fn expired_negatives_do_not_pile_up() {
    let dir = tempfile::tempdir().unwrap();
    let c = cache(
        dir.path(),
        Config {
            negative_ttl: Duration::from_millis(30),
            ..Config::default()
        },
    );
    for i in 0..20 {
        c.put(&key(&format!("app-{i}")), None);
    }
    std::thread::sleep(Duration::from_millis(60));
    c.put(&key("last"), None);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

/// A file a crash cut short is fetched again, not shown.
#[test]
fn a_truncated_entry_is_a_miss() {
    let dir = tempfile::tempdir().unwrap();
    let c = cache(dir.path(), Config::default());
    c.put(&key("cut"), Some(&png(64, 64)));
    let (png2, _, _) = c.paths(&key("cut")).unwrap();
    let whole = std::fs::read(&png2).unwrap();
    std::fs::write(&png2, &whole[..whole.len() / 2]).unwrap();
    c.clear_memory();
    assert_eq!(c.lookup(&key("cut")), Lookup::Miss);
}

/// What was stored last is what a lookup finds, also once memory forgot it.
#[test]
fn an_icon_stored_after_no_icon_is_found() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        memory_entries: 1,
        ..Config::default()
    };
    let c = cache(dir.path(), config);
    c.put(&key("a"), None);
    assert_eq!(c.lookup(&key("a")), Lookup::Negative);
    c.put(&key("a"), Some(&png(8, 8)));
    c.put(&key("b"), Some(&png(8, 8)));
    assert!(matches!(c.lookup(&key("a")), Lookup::Hit(_)));
}

/// An app that lost its icon does not keep showing the old one, now or after
/// the "no icon" answer expired.
#[test]
fn no_icon_stored_after_an_icon_replaces_it() {
    let dir = tempfile::tempdir().unwrap();
    let c = cache(dir.path(), Config::default());
    let svg = br#"<svg xmlns="http://www.w3.org/2000/svg"/>"#;
    for source in [png(8, 8), svg.to_vec()] {
        c.put(&key("a"), Some(&source));
        c.put(&key("a"), None);
        assert_eq!(c.lookup(&key("a")), Lookup::Negative);
        assert_eq!(c.memory.lock().unwrap().bytes, 0);
        std::fs::remove_file(c.negative_path(&key("a")).unwrap()).unwrap();
        c.clear_memory();
        assert_eq!(c.lookup(&key("a")), Lookup::Miss);
    }
}

/// A guest names its apps: no name reads as another app's name and version.
#[test]
fn keys_with_a_separator_in_a_part_do_not_collide() {
    let sep = "a\u{1f}b";
    let keys = [
        IconKey::new("s", sep, ""),
        IconKey::new("s", "a", "b\u{1f}"),
        IconKey::new(sep, "", ""),
        IconKey::new("s", "a\u{1e}fb", ""),
        IconKey::new("s", "a\u{1e}b", ""),
    ];
    for (i, a) in keys.iter().enumerate() {
        for b in &keys[i + 1..] {
            assert_ne!(a.stem(), b.stem(), "{a:?} {b:?}");
        }
    }
    // Every other key is what it was (the SHA-256 of "s\u{1f}a\u{1f}1"):
    // caches on disk stay valid.
    assert_eq!(
        IconKey::new("s", "a", "1").stem(),
        "173de16614182a95a762424018f5be3f"
    );
}

/// A fetch that lands between another caller's lookup and its claim of the
/// key is found, not made again.
#[test]
fn a_fetch_that_just_landed_is_not_made_again() {
    const ROUNDS: usize = 20_000;
    let config = Config {
        memory_entries: ROUNDS,
        ..Config::default()
    };
    let cache = IconCache::new(None, config);
    let icon = png(8, 8);
    let start = std::sync::Barrier::new(4);
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .build()
                    .unwrap();
                for round in 0..ROUNDS {
                    // Most apps here have no icon (an icon takes long to scale).
                    let source = (round % 64 == 0).then(|| icon.clone());
                    let key = key(&format!("app-{round}"));
                    start.wait();
                    let got = rt
                        .block_on(cache.get_or_fetch(&key, || async { Ok::<_, ()>(source) }))
                        .unwrap();
                    assert_eq!(got.is_some(), round % 64 == 0);
                }
            });
        }
    });
    assert_eq!(cache.stats().fetched, ROUNDS as u64);
}

/// "No icon" read from the disk is as old as its file: a process that starts
/// late does not hold on to it for another whole lifetime.
#[test]
fn a_negative_from_the_disk_keeps_its_age() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        negative_ttl: Duration::from_secs(60),
        ..Config::default()
    };
    let k = key("none");
    cache(dir.path(), config).put(&k, None);
    let file = dir.path().join(format!("{}.none", k.stem()));
    let found = SystemTime::now() - Duration::from_millis(59_000);
    let opened = std::fs::File::options().write(true).open(&file).unwrap();
    opened.set_modified(found).unwrap();
    let late = cache(dir.path(), config);
    assert_eq!(late.lookup(&k), Lookup::Negative);
    std::thread::sleep(Duration::from_millis(1_200));
    assert_eq!(late.lookup(&k), Lookup::Miss);
}
