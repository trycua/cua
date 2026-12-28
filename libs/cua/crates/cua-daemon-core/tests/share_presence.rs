//! Team and public shares go live only after the user confirmed them: a
//! recording stand-in for the presence prompt, the fake relay and Spaces
//! API, and the real share hub and gateway in a temporary home.
#![cfg(all(unix, feature = "spaces"))]

use cua_daemon_core::share_hub::{CreateShare, ShareHub, TcpRequest};
use cua_daemon_core::{Error, Runtime, RuntimeConfig};
use cua_host::testing::{FakeRelay, FakeSpacesApi};
use cua_share::{Access, Share, Target};
use cua_spaces::RelayAccount;
use cua_spaces::relay::StaticToken;
use cua_spaces::share::ShareConsent;
use cua_spacesd_client::testing::{MockAuth, MockServer};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MACHINE: &str = "0123456789abcdef0123456789abcdef";

type Hook = Box<dyn Fn() + Send + Sync>;

/// Answers every prompt with `allow`, after running `during`.
#[derive(Default)]
struct Presence {
    allow: bool,
    during: Option<Hook>,
    asked: Mutex<Vec<String>>,
}

impl ShareConsent for Presence {
    fn confirm(&self, reason: &str) -> Result<(), String> {
        self.asked.lock().unwrap().push(reason.to_string());
        if let Some(f) = &self.during {
            f();
        }
        if self.allow {
            Ok(())
        } else {
            Err("the user declined".into())
        }
    }
}

impl Presence {
    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

struct Rig {
    dir: tempfile::TempDir,
    rt: Runtime,
    hub: Arc<ShareHub>,
    _relay: FakeRelay,
}

impl Rig {
    async fn new() -> Rig {
        cua_vmm::experiments::set_enabled(cua_vmm::experiments::Gate::TcpShares, Some(true));
        // Short: the gateway's socket path has a length limit.
        let dir = tempfile::Builder::new()
            .prefix("cua-sp-")
            .tempdir_in("/tmp")
            .unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join("host")).unwrap();
        let relay = FakeRelay::start().await;
        relay.add_account("ada-token", "ada", Some("ada@example.com"));
        let mut account = RelayAccount::new(&relay.url, Arc::new(StaticToken("ada-token".into())));
        let api = FakeSpacesApi::start().await;
        api.add_account("ada-token", "ada", "ada@example.com");
        let org = api.add_org("acme", "Acme", "ada", &["team_machines"]);
        account.spaces_api = Some(api.url.clone());
        account
            .client()
            .await
            .unwrap()
            .register(
                "ada-token",
                &serde_json::from_value(serde_json::json!({"id": MACHINE, "name": "studio"}))
                    .unwrap(),
            )
            .await
            .unwrap();
        relay.set_online(MACHINE, true, "9.9.9");
        account
            .spaces_api()
            .unwrap()
            .add_org_machine("ada-token", &org, MACHINE, "macos", "studio")
            .await
            .unwrap();
        std::fs::write(
            home.join("host/config.json"),
            serde_json::json!({"mode": "relay", "relay_url": relay.url, "name": "studio",
                "machine_id": MACHINE, "runner": "process", "driver_bin": "/bin/true",
                "share_desktop": false})
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            home.join("host/host.json"),
            r#"{"owner":"ada","owner_email":"ada@example.com"}"#,
        )
        .unwrap();
        let rt = Runtime::new(RuntimeConfig {
            state_dir: Some(home.join("sandboxes")),
            spaces_home: Some(home.join("spaces")),
            ..Default::default()
        })
        .unwrap();
        rt.spaces().set_relay(Some(account));
        rt.start_shares(&home).await.unwrap();
        let hub = rt.share_hub().unwrap().clone();
        Rig {
            dir,
            rt,
            hub,
            _relay: relay,
        }
    }

    fn answer(&self, allow: bool) -> Arc<Presence> {
        self.presence(Presence {
            allow,
            ..Default::default()
        })
    }

    fn presence(&self, p: Presence) -> Arc<Presence> {
        let p = Arc::new(p);
        self.rt.spaces().set_share_consent(Some(p.clone()));
        p
    }

    /// Writes a file and returns its canonical path.
    fn file(&self, name: &str) -> PathBuf {
        let p = self.dir.path().join(name);
        std::fs::write(&p, "contents").unwrap();
        std::fs::canonicalize(p).unwrap()
    }

    async fn create(&self, req: CreateShare) -> Result<Share, Error> {
        self.hub.create(&self.rt, req).await
    }

    /// `req` is refused with nobody to ask and when the user declines, and
    /// neither leaves a share; returns what the prompt said.
    async fn refused(&self, req: &CreateShare) -> String {
        self.rt.spaces().set_share_consent(None);
        let e = self.create(req.clone()).await.unwrap_err();
        assert!(matches!(e, Error::PermissionDenied(_)), "{e:?}");
        assert!(e.to_string().contains("cannot ask"), "{e}");
        assert!(self.hub.list().is_empty());

        let no = self.answer(false);
        let e = self.create(req.clone()).await.unwrap_err();
        assert!(matches!(e, Error::PermissionDenied(_)), "{e:?}");
        assert!(e.to_string().contains("the user declined"), "{e}");
        assert!(self.hub.list().is_empty());
        let asked = no.asked();
        assert_eq!(asked.len(), 1, "{asked:?}");
        asked.into_iter().next().unwrap()
    }

    async fn space(&self) -> (MockServer, String) {
        let env = MockServer::start(MockAuth::default()).await;
        let id = self
            .rt
            .spaces()
            .add(&env.url(), None, Some("mc".into()))
            .await
            .unwrap()
            .id;
        (env, id)
    }
}

fn web(target: Target, access: Access, ttl: Option<u64>) -> CreateShare {
    CreateShare {
        target,
        access,
        ttl: ttl.map(Duration::from_secs),
        name: None,
        tcp: None,
        origin: None,
    }
}

fn tcp(space: &str, origin: Option<&str>) -> CreateShare {
    CreateShare {
        target: Target::SpacePort {
            space: space.into(),
            port: 25565,
        },
        access: Access::Public,
        ttl: Some(Duration::from_secs(600)),
        name: None,
        tcp: Some(TcpRequest {
            route: "relay".into(),
            // A caller's own word never stands in for the user's.
            consent: true,
            ..Default::default()
        }),
        origin: origin.map(str::to_string),
    }
}

#[tokio::test]
async fn a_public_file_goes_live_only_when_confirmed() {
    let r = Rig::new().await;
    let path = r.file("report.html");
    let req = web(
        Target::File { path: path.clone() },
        Access::Public,
        Some(600),
    );
    let asked = r.refused(&req).await;
    assert!(asked.contains("publicly"), "{asked}");
    assert!(asked.contains("for 10m"), "{asked}");
    assert!(asked.ends_with(&path.display().to_string()), "{asked}");

    let yes = r.answer(true);
    let s = r.create(req).await.unwrap();
    assert_eq!(yes.asked(), vec![asked]);
    assert_eq!(r.hub.list().len(), 1);
    let got = cua_share::probe_unix(&r.hub.socket(), &format!("/share/pub/{}/", s.key), None)
        .await
        .unwrap();
    assert_eq!(got.status, 200);
    let audit = std::fs::read_to_string(r.dir.path().join("home/share/audit.jsonl")).unwrap();
    assert!(audit.contains("\"action\":\"create\""), "{audit}");
    assert!(
        !audit.contains(&s.key),
        "the audit log holds a public token"
    );

    // The expiry a public share gets by default is in the prompt too.
    let yes = r.answer(true);
    r.create(web(Target::File { path }, Access::Public, None))
        .await
        .unwrap();
    assert!(yes.asked()[0].contains("for 1h"), "{:?}", yes.asked());
}

#[tokio::test]
async fn a_dotfile_behind_a_symlink_is_named_by_its_real_path() {
    let r = Rig::new().await;
    let key = r.file(".private.key");
    let link = r.dir.path().join("notes.txt");
    std::os::unix::fs::symlink(&key, &link).unwrap();
    let asked = r
        .refused(&web(Target::File { path: link }, Access::Public, None))
        .await;
    assert!(asked.ends_with(&key.display().to_string()), "{asked}");
    assert!(!asked.contains("notes.txt"), "{asked}");
}

#[tokio::test]
async fn a_public_port_of_this_computer_or_a_space_needs_the_user() {
    let r = Rig::new().await;
    let asked = r
        .refused(&web(Target::Port { port: 3000 }, Access::Public, Some(900)))
        .await;
    assert!(
        asked.contains("port 3000 of this computer") && asked.contains("for 15m"),
        "{asked}"
    );
    let (_env, space) = r.space().await;
    let target = Target::SpacePort {
        space: space.clone(),
        port: 8080,
    };
    let asked = r.refused(&web(target, Access::Public, None)).await;
    assert!(asked.contains("port 8080 of the Space"), "{asked}");
    assert!(asked.contains(&space), "{asked}");
}

#[tokio::test]
async fn a_team_share_goes_live_only_when_confirmed() {
    let r = Rig::new().await;
    let path = r.file("plan.md");
    let port = web(Target::Port { port: 3000 }, Access::Team, None);
    let asked = r.refused(&port).await;
    assert!(
        asked.contains("with your team") && asked.contains("until you stop it"),
        "{asked}"
    );
    let file = web(Target::File { path: path.clone() }, Access::Team, Some(60));
    let asked = r.refused(&file).await;
    assert!(
        asked.contains("for 1m") && asked.ends_with(&path.display().to_string()),
        "{asked}"
    );
    r.answer(true);
    let s = r.create(file).await.unwrap();
    assert_eq!((s.access, s.teams.len()), (Access::Team, 1));
}

#[tokio::test]
async fn a_private_share_never_asks() {
    let r = Rig::new().await;
    let no = r.answer(false);
    let path = r.file("report.html");
    r.create(web(Target::File { path }, Access::Private, None))
        .await
        .unwrap();
    r.rt.spaces().set_share_consent(None);
    r.create(web(Target::Port { port: 3000 }, Access::Private, None))
        .await
        .unwrap();
    assert!(no.asked().is_empty());
}

#[tokio::test]
async fn a_file_swapped_while_the_prompt_is_open_is_not_shared() {
    let r = Rig::new().await;
    let shown = r.file("report.html");
    let other = r.file("other.txt");
    let path = shown.clone();
    r.presence(Presence {
        allow: true,
        during: Some(Box::new(move || {
            std::fs::remove_file(&shown).unwrap();
            std::os::unix::fs::symlink(&other, &shown).unwrap();
        })),
        ..Default::default()
    });
    let e = r
        .create(web(Target::File { path }, Access::Public, None))
        .await
        .unwrap_err();
    assert!(matches!(e, Error::PermissionDenied(_)), "{e:?}");
    assert!(r.hub.list().is_empty());
}

#[tokio::test]
async fn a_prompt_that_crashes_shares_nothing() {
    let r = Rig::new().await;
    r.presence(Presence {
        allow: true,
        during: Some(Box::new(|| panic!("the prompt crashed"))),
        ..Default::default()
    });
    r.create(web(Target::Port { port: 3000 }, Access::Public, None))
        .await
        .unwrap_err();
    assert!(r.hub.list().is_empty());
}

#[tokio::test]
async fn a_public_tcp_share_needs_the_user_whatever_the_caller_says() {
    let r = Rig::new().await;
    let (_env, space) = r.space().await;
    let asked = r.refused(&tcp(&space, None)).await;
    assert!(
        asked.contains("publicly over TCP") && asked.contains("for 10m"),
        "{asked}"
    );
    assert!(asked.contains("port 25565 of the Space"), "{asked}");
    // Confirmed, it goes on to the route (the fake relay carries no TCP).
    let yes = r.answer(true);
    let e = r.create(tcp(&space, None)).await.unwrap_err();
    assert!(!matches!(e, Error::PermissionDenied(_)), "{e:?}");
    assert_eq!(yes.asked(), vec![asked]);
}

#[tokio::test]
async fn approving_an_agents_share_needs_the_user_and_a_no_keeps_it_waiting() {
    let r = Rig::new().await;
    let (_env, space) = r.space().await;
    let no = r.answer(false);
    // Asking is free: the share waits, as before.
    let s = r.create(tcp(&space, Some(&space))).await.unwrap();
    assert_eq!(s.waiting.as_ref().unwrap().reason, "approval");
    assert!(no.asked().is_empty());

    let e = r.hub.approve(&r.rt, &s.handle, true).await.unwrap_err();
    assert!(matches!(e, Error::PermissionDenied(_)), "{e:?}");
    let asked = no.asked();
    assert!(
        asked[0].contains("asked for by an agent in") && asked[0].contains("from now on"),
        "{asked:?}"
    );
    assert_eq!(r.hub.list().len(), 1);
    assert!(r.hub.list()[0].waiting.is_some());
    assert!(r.hub.settings().always_allow_spaces.is_empty());

    // Withdrawn while the prompt is open: a yes finds nothing to approve.
    let (hub, rt, id) = (r.hub.clone(), r.rt.clone(), s.handle.clone());
    r.presence(Presence {
        allow: true,
        during: Some(Box::new(move || {
            hub.stop(&rt, Some(&id), false).unwrap();
        })),
        ..Default::default()
    });
    let e = r.hub.approve(&r.rt, &s.handle, true).await.unwrap_err();
    assert!(matches!(e, Error::NotFound(_)), "{e:?}");
    assert!(r.hub.settings().always_allow_spaces.is_empty());
}

/// An agent withdraws its waiting share while the prompt is open and queues
/// another one *named* like it, for longer and on another port.
#[tokio::test]
async fn a_share_swapped_in_under_the_same_name_is_not_approved() {
    let r = Rig::new().await;
    let (_env, space) = r.space().await;
    let mut first = tcp(&space, Some(&space));
    first.ttl = Some(Duration::from_secs(60));
    let s = r.create(first).await.unwrap();

    let (hub, rt, id, sp) = (r.hub.clone(), r.rt.clone(), s.handle.clone(), space.clone());
    let yes = r.presence(Presence {
        allow: true,
        during: Some(Box::new(move || {
            hub.stop_from(&rt, &sp, Some(&id), false).unwrap();
            let mut other = tcp(&sp, Some(&sp));
            other.target = Target::SpacePort {
                space: sp.clone(),
                port: 25566,
            };
            other.ttl = Some(Duration::from_secs(24 * 3600));
            other.name = Some(id.clone());
            let s = tokio::runtime::Handle::current()
                .block_on(hub.create(&rt, other))
                .unwrap();
            assert!(s.waiting.is_some());
        })),
        ..Default::default()
    });
    let e = r.hub.approve(&r.rt, &s.handle, true).await.unwrap_err();
    assert!(matches!(e, Error::NotFound(_)), "{e:?}");
    assert_eq!(yes.asked().len(), 1);
    assert!(r.hub.settings().always_allow_spaces.is_empty());
    // The other one still waits: nobody confirmed it.
    let left = r.hub.list();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].name.as_deref(), Some(s.handle.as_str()));
    assert!(left[0].waiting.is_some());
}

#[tokio::test]
async fn an_id_is_never_taken_for_another_shares_name() {
    let r = Rig::new().await;
    let (_env, space) = r.space().await;
    let s = r.create(tcp(&space, Some(&space))).await.unwrap();
    let mut other = tcp(&space, Some(&space));
    other.target = Target::SpacePort { space, port: 25566 };
    other.name = Some(s.handle.clone());
    let other = r.create(other).await.unwrap();
    // Whichever comes first in the file.
    let file = r.dir.path().join("home/share/pending.json");
    let mut v: Vec<serde_json::Value> =
        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    v.reverse();
    std::fs::write(&file, serde_json::to_vec(&v).unwrap()).unwrap();
    assert_eq!(r.hub.deny(&s.handle).unwrap().handle, s.handle);
    assert_eq!(r.hub.list()[0].handle, other.handle);
}

#[tokio::test]
async fn a_waiting_share_changed_while_the_prompt_is_open_is_not_approved() {
    let r = Rig::new().await;
    let (_env, space) = r.space().await;
    let s = r.create(tcp(&space, Some(&space))).await.unwrap();
    let file = r.dir.path().join("home/share/pending.json");
    r.presence(Presence {
        allow: true,
        during: Some(Box::new(move || {
            let mut v: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            v[0]["req"]["ttl"]["secs"] = 86_400.into();
            std::fs::write(&file, v.to_string()).unwrap();
        })),
        ..Default::default()
    });
    let e = r.hub.approve(&r.rt, &s.handle, true).await.unwrap_err();
    assert!(matches!(e, Error::PermissionDenied(_)), "{e:?}");
    assert!(r.hub.list()[0].waiting.is_some());
    assert!(r.hub.settings().always_allow_spaces.is_empty());
}

#[tokio::test]
async fn settings_tightened_while_the_prompt_is_open_stay_tight() {
    let r = Rig::new().await;
    let mut open = r.hub.settings();
    open.approve_agent_shares = false;
    let mut tight = r.hub.settings();
    tight.default_allow = vec!["203.0.113.7/32".into()];
    tight.relay_fallback = false;
    let (hub, rt, saved) = (r.hub.clone(), r.rt.clone(), tight.clone());
    let yes = r.presence(Presence {
        allow: true,
        during: Some(Box::new(move || {
            tokio::runtime::Handle::current()
                .block_on(hub.change_settings(&rt, saved.clone()))
                .unwrap();
        })),
        ..Default::default()
    });
    let e = r.hub.change_settings(&r.rt, open).await.unwrap_err();
    assert!(matches!(e, Error::PermissionDenied(_)), "{e:?}");
    assert_eq!(yes.asked().len(), 1);
    assert_eq!(r.hub.settings(), tight);
}

#[tokio::test]
async fn letting_agents_share_without_asking_needs_the_user() {
    let r = Rig::new().await;
    let (_env, space) = r.space().await;
    let mut open = r.hub.settings();
    open.approve_agent_shares = false;
    r.rt.spaces().set_share_consent(None);
    let e = r
        .hub
        .change_settings(&r.rt, open.clone())
        .await
        .unwrap_err();
    assert!(matches!(e, Error::PermissionDenied(_)), "{e:?}");
    let no = r.answer(false);
    r.hub
        .change_settings(&r.rt, open.clone())
        .await
        .unwrap_err();
    assert_eq!(no.asked().len(), 1);
    assert!(r.hub.settings().approve_agent_shares);

    // Confirmed once, that Space's agents then share without a prompt.
    let yes = r.answer(true);
    r.hub.change_settings(&r.rt, open).await.unwrap();
    assert_eq!(yes.asked().len(), 1);
    let no = r.answer(false);
    let e = r.create(tcp(&space, Some(&space))).await.unwrap_err();
    assert!(!matches!(e, Error::PermissionDenied(_)), "{e:?}");
    // Tightening never asks.
    r.hub
        .change_settings(&r.rt, Default::default())
        .await
        .unwrap();
    assert!(no.asked().is_empty());
}
