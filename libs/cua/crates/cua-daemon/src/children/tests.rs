//! What a Space's spawn channel answers, attacked from inside the Space: a
//! sibling, an ancestor, another tree, a guessed id, a name that collides
//! with another Space, a replayed or copied capability, and owner calls.
//! In-process: the channel's app on an in-memory stream, no VM.

use std::sync::Arc;

use cua_proto::daemon::v1::{
    self as pb, daemon_service_client::DaemonServiceClient,
    space_service_client::SpaceServiceClient,
};
use cua_spaces::registry::Credential;
use tonic::{Code, Request};

use super::api::LABEL_PARENT;
use crate::server::Shared;
use crate::{Runtime, RuntimeConfig};

struct World {
    _home: tempfile::TempDir,
    shared: Arc<Shared>,
}

/// root ── a ── a1 ("dup")
///      └─ b
/// other ── o1
/// owner-dup ("dup", a Space of the owner's own)
fn world() -> World {
    world_with(vec![])
}

fn world_with(extensions: Vec<Arc<dyn crate::extension::DaemonExtension>>) -> World {
    world_on(extensions, None)
}

fn world_on(
    extensions: Vec<Arc<dyn crate::extension::DaemonExtension>>,
    local: Option<Arc<dyn cua_sandbox_core::LocalRuntime>>,
) -> World {
    let home = tempfile::tempdir().unwrap();
    let runtime = Runtime::new(RuntimeConfig {
        state_dir: Some(home.path().join("sandboxes")),
        spaces_home: Some(home.path().to_path_buf()),
        extensions,
        local,
        ..Default::default()
    })
    .unwrap();
    let shared = Shared::for_tests(runtime);
    let spaces = shared.runtime.spaces();
    let add = |id: &str, name: &str, parent: Option<(&str, &str, u32)>| {
        spaces
            .registry()
            .upsert(
                pb::Space {
                    id: id.into(),
                    name: name.into(),
                    ..Default::default()
                },
                Credential::default(),
            )
            .unwrap();
        if let Some((parent, root, depth)) = parent {
            spaces
                .registry()
                .update_meta(id, |m| {
                    m.parent = Some(parent.into());
                    m.root = Some(root.into());
                    m.depth = depth;
                    m.origin = Some("child".into());
                    m.labels.insert(LABEL_PARENT.into(), parent.into());
                })
                .unwrap();
        }
    };
    add("local:root", "root", None);
    add("local:a", "a", Some(("local:root", "local:root", 1)));
    add("local:a1", "dup", Some(("local:a", "local:root", 2)));
    add("local:b", "b", Some(("local:root", "local:root", 1)));
    add("local:other", "other", None);
    add("local:o1", "o1", Some(("local:other", "local:other", 1)));
    add("local:owner-dup", "dup", None);
    World {
        _home: home,
        shared,
    }
}

type Chan = tonic::transport::Channel;

/// A client of `space`'s channel (as the guest dials it).
async fn channel(shared: &Arc<Shared>, space: &str) -> Chan {
    let app = super::channel_app(shared.clone(), space.to_owned());
    tonic::transport::Endpoint::from_static("http://127.0.0.1:41234")
        .connect_with_connector(tower::service_fn(move |_: http::Uri| {
            let app = app.clone();
            async move {
                let (ours, theirs) = tokio::io::duplex(1 << 20);
                tokio::spawn(super::serve_stream(app, theirs));
                Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(ours))
            }
        }))
        .await
        .unwrap()
}

fn with<T>(token: &str, msg: T) -> Request<T> {
    let mut r = Request::new(msg);
    r.metadata_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    r
}

fn mint(shared: &Shared, space: &str, root: &str, depth: u32) -> String {
    shared
        .spawn_authority()
        .unwrap()
        .mint(space, root, depth, 2, 3600)
}

#[tokio::test]
async fn a_space_sees_only_its_own_subtree() {
    let w = world();
    let cap = mint(&w.shared, "local:a", "local:root", 1);
    let mut c = SpaceServiceClient::new(channel(&w.shared, "local:a").await);
    let list = c
        .list_spaces(with(&cap, pb::ListSpacesRequest::default()))
        .await
        .unwrap()
        .into_inner();
    let ids: Vec<_> = list.spaces.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, ["local:a1"]);

    // The root sees its whole tree, and nothing of the other tree or the
    // owner's own Spaces.
    let root_cap = mint(&w.shared, "local:root", "local:root", 0);
    let mut r = SpaceServiceClient::new(channel(&w.shared, "local:root").await);
    let mut ids: Vec<String> = r
        .list_spaces(with(&root_cap, pb::ListSpacesRequest::default()))
        .await
        .unwrap()
        .into_inner()
        .spaces
        .into_iter()
        .map(|s| s.id)
        .collect();
    ids.sort();
    assert_eq!(ids, ["local:a", "local:a1", "local:b"]);
}

#[tokio::test]
async fn siblings_ancestors_other_trees_and_guesses_read_as_missing() {
    let w = world();
    let cap = mint(&w.shared, "local:a", "local:root", 1);
    let mut c = SpaceServiceClient::new(channel(&w.shared, "local:a").await);
    for target in [
        "local:b",
        "local:root",
        "local:a",
        "local:o1",
        "local:other",
        "local:owner-dup",
        "local:does-not-exist",
        "b",
        "root",
    ] {
        let e = c
            .resolve_space(with(
                &cap,
                pb::ResolveSpaceRequest {
                    space: target.into(),
                },
            ))
            .await
            .unwrap_err();
        assert_eq!(e.code(), Code::NotFound, "{target}");
        assert_eq!(
            e.message(),
            super::api::not_found(target).message(),
            "{target}"
        );
        let e = c
            .delete_space(with(
                &cap,
                pb::DeleteSpaceRequest {
                    space: target.into(),
                    keep_children: false,
                },
            ))
            .await
            .unwrap_err();
        assert_eq!(e.code(), Code::NotFound, "delete {target}");
        let e = c
            .call_space_tool(with(
                &cap,
                pb::CallSpaceToolRequest {
                    name: "space_bash".into(),
                    arguments_json: serde_json::json!({"space": target, "command": "id"})
                        .to_string(),
                },
            ))
            .await
            .unwrap_err();
        assert_eq!(e.code(), Code::NotFound, "space_bash {target}");
        let e = c
            .set_space_lifetime(with(
                &cap,
                pb::SetSpaceLifetimeRequest {
                    space: target.into(),
                    ..Default::default()
                },
            ))
            .await
            .unwrap_err();
        assert_eq!(e.code(), Code::NotFound, "lifetime {target}");
    }
    // Nothing was deleted.
    let left = w.shared.runtime.spaces().registry().list().unwrap().len();
    assert_eq!(left, 7);
}

#[tokio::test]
async fn a_name_shared_with_the_owners_space_means_the_child() {
    let w = world();
    let cap = mint(&w.shared, "local:a", "local:root", 1);
    let mut c = SpaceServiceClient::new(channel(&w.shared, "local:a").await);
    let s = c
        .resolve_space(with(
            &cap,
            pb::ResolveSpaceRequest {
                space: "dup".into(),
            },
        ))
        .await
        .unwrap()
        .into_inner()
        .space
        .unwrap();
    assert_eq!(s.id, "local:a1");
}

#[tokio::test]
async fn only_this_spaces_live_capability_opens_its_channel() {
    let w = world();
    let mut c = SpaceServiceClient::new(channel(&w.shared, "local:a").await);
    let list = |c: &mut SpaceServiceClient<Chan>, token: Option<String>| {
        let mut c = c.clone();
        async move {
            let mut r = Request::new(pb::ListSpacesRequest::default());
            if let Some(t) = token {
                r.metadata_mut()
                    .insert("authorization", format!("Bearer {t}").parse().unwrap());
            }
            c.list_spaces(r).await.map(|_| ()).map_err(|e| e.code())
        }
    };
    // None, garbage, the owner's daemon token.
    assert_eq!(list(&mut c, None).await, Err(Code::Unauthenticated));
    assert_eq!(
        list(&mut c, Some("nope".into())).await,
        Err(Code::Unauthenticated)
    );
    assert_eq!(
        list(&mut c, Some(w.shared.token.clone())).await,
        Err(Code::Unauthenticated)
    );
    // A sibling's, its parent's, its child's: live capabilities, but of
    // other Spaces (copied out of a snapshot, a fork, a shared folder).
    for (space, root, depth) in [
        ("local:b", "local:root", 1),
        ("local:root", "local:root", 0),
        ("local:a1", "local:root", 2),
    ] {
        let other = mint(&w.shared, space, root, depth);
        assert_eq!(
            list(&mut c, Some(other)).await,
            Err(Code::Unauthenticated),
            "{space}'s capability"
        );
    }
    // Its own, then replaced (renewed, or restored from a snapshot): the old
    // one is dead.
    let old = mint(&w.shared, "local:a", "local:root", 1);
    assert_eq!(list(&mut c, Some(old.clone())).await, Ok(()));
    let new = mint(&w.shared, "local:a", "local:root", 1);
    assert_eq!(list(&mut c, Some(old)).await, Err(Code::Unauthenticated));
    assert_eq!(list(&mut c, Some(new.clone())).await, Ok(()));
    // Revoked (children turned off, the Space deleted).
    w.shared.spawn_authority().unwrap().revoke("local:a");
    assert_eq!(list(&mut c, Some(new)).await, Err(Code::Unauthenticated));
}

#[tokio::test]
async fn owner_calls_are_refused_and_the_daemon_token_never_shows() {
    let w = world();
    let cap = mint(&w.shared, "local:a", "local:root", 1);
    let chan = channel(&w.shared, "local:a").await;
    let mut c = SpaceServiceClient::new(chan.clone());
    let e = c
        .list_hosts(with(&cap, pb::ListHostsRequest::default()))
        .await
        .unwrap_err();
    assert_eq!(e.code(), Code::PermissionDenied);
    let e = c
        .add_space(with(&cap, pb::AddSpaceRequest::default()))
        .await
        .unwrap_err();
    assert_eq!(e.code(), Code::PermissionDenied);
    let e = c
        .set_space_egress(with(&cap, pb::SetSpaceEgressRequest::default()))
        .await
        .unwrap_err();
    assert_eq!(e.code(), Code::PermissionDenied);
    // Owner tools through the tool call: refused by name.
    for tool in [
        "share_space",
        "cloud_connect",
        "create_space",
        "agent_start",
    ] {
        let e = c
            .call_space_tool(with(
                &cap,
                pb::CallSpaceToolRequest {
                    name: tool.into(),
                    arguments_json: serde_json::json!({"space": "local:a1"}).to_string(),
                },
            ))
            .await
            .unwrap_err();
        assert_eq!(e.code(), Code::PermissionDenied, "{tool}");
    }
    let info = DaemonServiceClient::new(chan)
        .get_info(with(&cap, pb::GetInfoRequest::default()))
        .await
        .unwrap()
        .into_inner();
    assert!(info.loopback_token.is_empty() && info.loopback_url.is_empty());
    assert!(info.socket_path.is_empty());
    assert!(info.features.contains(&super::CHILDREN_FEATURE.to_string()));
}

#[tokio::test]
async fn a_create_becomes_a_child_or_a_plain_refusal() {
    let w = world();
    let scoped = super::api::Scoped {
        shared: w.shared.clone(),
        space: "local:a".into(),
    };
    let claims = |depth| super::capability::Claims {
        space: "local:a".into(),
        root: "local:root".into(),
        depth,
        max_depth: 2,
        exp: u64::MAX,
        iat: 0,
        jti: String::new(),
        kid: String::new(),
    };
    let r = scoped
        .child_request(&claims(1), pb::CreateSpaceRequest::default())
        .unwrap();
    assert_eq!(r.location, "local");
    assert_eq!(r.name, "a.c1");
    // On this machine the record's tree fields place it, not labels.
    assert_eq!(r.parent, "local:a");
    assert!(r.labels.is_empty(), "{:?}", r.labels);

    let refuse = |depth, req: pb::CreateSpaceRequest| {
        scoped
            .child_request(&claims(depth), req)
            .unwrap_err()
            .code()
    };
    // Deeper than the tree allows.
    assert_eq!(refuse(2, Default::default()), Code::ResourceExhausted);
    // Another machine or a linked cloud is allowed (inside the budget); an
    // address is not; nor are reuse, durable and volumes.
    assert!(
        scoped
            .child_request(
                &claims(1),
                pb::CreateSpaceRequest {
                    location: "aws".into(),
                    ..Default::default()
                }
            )
            .is_ok()
    );
    assert_eq!(
        refuse(
            1,
            pb::CreateSpaceRequest {
                location: "direct:10.0.0.9:7400".into(),
                ..Default::default()
            }
        ),
        Code::FailedPrecondition
    );
    assert_eq!(
        refuse(
            1,
            pb::CreateSpaceRequest {
                reuse: true,
                ..Default::default()
            }
        ),
        Code::InvalidArgument
    );
    assert_eq!(
        refuse(
            1,
            pb::CreateSpaceRequest {
                durable: true,
                ..Default::default()
            }
        ),
        Code::InvalidArgument
    );
    // An image of the computer it runs on (a file, a saved machine), wherever
    // the child goes; a published one is fine.
    for location in ["", "auto", "aws"] {
        let from = |image: &str| pb::CreateSpaceRequest {
            image: image.into(),
            location: location.into(),
            ..Default::default()
        };
        for image in ["disk:/data/a.qcow2", "/data/a", "checkpoint:a", "build:a"] {
            assert_eq!(
                refuse(1, from(image)),
                Code::PermissionDenied,
                "{image} at {location:?}"
            );
        }
        let r = scoped.child_request(&claims(1), from("etc/hosts")).unwrap();
        assert_eq!(r.image, "docker.io/etc/hosts:latest");
        let r = scoped.child_request(&claims(1), from("linux")).unwrap();
        assert_eq!(r.image, "linux");
    }
    // A forged tree position.
    assert_eq!(
        refuse(
            1,
            pb::CreateSpaceRequest {
                labels: [(LABEL_PARENT.to_string(), "local:other".to_string())].into(),
                ..Default::default()
            }
        ),
        Code::InvalidArgument
    );
    assert_eq!(
        refuse(
            1,
            pb::CreateSpaceRequest {
                parent: "local:other".into(),
                ..Default::default()
            }
        ),
        Code::InvalidArgument
    );
    // A network more open than the caller's.
    assert_eq!(
        refuse(
            1,
            pb::CreateSpaceRequest {
                widen: true,
                ..Default::default()
            }
        ),
        Code::PermissionDenied
    );
    // Egress: the parent's rules, never wider.
    w.shared
        .runtime
        .spaces()
        .registry()
        .update_meta("local:a", |m| {
            m.egress = cua_spaces::egress::EgressPolicy {
                allow: vec![],
                deny: vec!["0.0.0.0/0".into()],
            }
        })
        .unwrap();
    let r = scoped
        .child_request(&claims(1), pb::CreateSpaceRequest::default())
        .unwrap();
    assert_eq!(r.egress.unwrap().deny, ["0.0.0.0/0"]);
    assert_eq!(
        refuse(
            1,
            pb::CreateSpaceRequest {
                egress: Some(pb::EgressPolicy {
                    allow: vec!["0.0.0.0/0".into()],
                    deny: vec![],
                }),
                ..Default::default()
            }
        ),
        Code::PermissionDenied
    );
}

/// From inside a Space with network rules: a run that would escape them (a
/// native job, host services, the owner's cloud) is refused with an
/// actionable reason, on the real channel, and records nothing.
#[tokio::test]
async fn a_restricted_space_cannot_start_a_run_that_escapes_its_rules() {
    let w = world();
    w.shared
        .runtime
        .spaces()
        .registry()
        .update_meta("local:a", |m| {
            m.network = Some(cua_spaces::network::NetworkSettings::none());
        })
        .unwrap();
    let cap = mint(&w.shared, "local:a", "local:root", 1);
    let mut c = SpaceServiceClient::new(channel(&w.shared, "local:a").await);
    for (what, params) in [
        (
            "a native job",
            serde_json::json!({"kind": "machine", "command": ["x"]}),
        ),
        (
            "an explicit native job",
            serde_json::json!({"jobs": [{"spec": {"kind": "machine", "argv": ["x"]}}]}),
        ),
        (
            "a native job in capitals",
            serde_json::json!({"kind": "Machine", "command": ["x"]}),
        ),
        (
            "a job that leaves its kind to a dedicated host",
            serde_json::json!({"kind": " ", "command": ["x"]}),
        ),
        (
            "the owner's cloud, pinned",
            serde_json::json!({"kind": "container", "on": "Cloud:AWS", "command": ["x"]}),
        ),
        (
            "host services",
            serde_json::json!({"services": ["compat:e2b"], "command": ["x"]}),
        ),
        (
            "the owner's cloud",
            serde_json::json!({"on": "modal", "command": ["x"]}),
        ),
        // The Space lies about where it is: the daemon's word wins, so this is
        // still refused as a native job from a closed Space.
        (
            "a forged parent",
            serde_json::json!({"kind": "machine", "env": {"CUA_PARENT_NETWORK": "{}"}, "command": ["x"]}),
        ),
    ] {
        let e = c
            .pool_request(with(
                &cap,
                pb::PoolRequestRequest {
                    target: String::new(),
                    method: "submit".into(),
                    params_json: params.to_string(),
                },
            ))
            .await
            .unwrap_err();
        assert_eq!(e.code(), Code::PermissionDenied, "{what}: {e}");
        assert!(
            e.message().contains("owner") || e.message().contains("network rules"),
            "{what}: the refusal says what to do: {e}"
        );
    }
    // Nothing was recorded for the refused runs.
    assert!(
        super::runs::Ledger::load(w.shared.runtime.spaces().home_dir())
            .runs
            .is_empty()
    );
}

#[tokio::test]
async fn a_childs_env_is_reachable_only_below_and_never_its_spawn_channel() {
    let w = world();
    let cap = mint(&w.shared, "local:a", "local:root", 1);
    let app = super::channel_app(w.shared.clone(), "local:a".into());
    let get = |space: &str, rest: &str| {
        let key = crate::passthrough::space_key(space);
        http::Request::builder()
            .method("POST")
            .uri(format!("/v1/spaces/{key}/env/{rest}"))
            .header("authorization", format!("Bearer {cap}"))
            .header("content-type", "application/grpc")
            .body(axum::body::Body::empty())
            .unwrap()
    };
    use tower::ServiceExt as _;
    let status = |r: http::Response<axum::body::Body>| {
        r.headers()
            .get("grpc-status")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    // A sibling's and the owner's: not found.
    for other in ["local:b", "local:owner-dup", "local:root"] {
        let r = app
            .clone()
            .oneshot(get(other, "cua.env.v1.SystemService/GetCapabilities"))
            .await
            .unwrap();
        assert_eq!(status(r).as_deref(), Some("5"), "{other}");
    }
    // Its own child's spawn channel belongs to the host.
    let r = app
        .clone()
        .oneshot(get("local:a1", "cua.env.v1.TunnelService/StartSpawn"))
        .await
        .unwrap();
    assert_eq!(status(r).as_deref(), Some("7"));
}

#[tokio::test]
async fn a_child_past_the_trees_budget_gets_a_plain_refusal() {
    let w = world();
    // root's tree holds a, a1 and b.
    w.shared
        .children
        .as_deref()
        .unwrap()
        .budget
        .set_budget(
            "local:root",
            super::budget::Budget {
                max_spaces: Some(3),
                ..Default::default()
            },
        )
        .unwrap();
    let cap = mint(&w.shared, "local:a", "local:root", 1);
    let mut c = SpaceServiceClient::new(channel(&w.shared, "local:a").await);
    let e = c
        .create_space(with(&cap, pb::CreateSpaceRequest::default()))
        .await
        .unwrap_err();
    assert_eq!(e.code(), Code::ResourceExhausted);
    assert!(e.message().contains("3 child Spaces"), "{}", e.message());
    // The refusal is in the audit log with who asked.
    let log = w
        .shared
        .runtime
        .spaces()
        .home_dir()
        .join("children-audit.jsonl");
    let text = std::fs::read_to_string(&log).expect("the refusal is audited");
    assert!(
        text.contains("\"refuse\"") && text.contains("space:local:a"),
        "{text}"
    );
    // Nothing was created, and nothing stays reserved.
    assert_eq!(
        w.shared.runtime.spaces().registry().list().unwrap().len(),
        7
    );

    // The Space reads its own tree's budget and use; it can't change it.
    let b = c
        .get_tree_budget(with(&cap, pb::GetTreeBudgetRequest::default()))
        .await
        .unwrap()
        .into_inner()
        .budget
        .unwrap();
    assert_eq!(
        (b.root.as_str(), b.max_spaces, b.spaces),
        ("local:root", 3, 3)
    );
    assert_eq!(b.max_vcpus, super::budget::DEFAULT_MAX_VCPUS);
    let e = c
        .set_tree_budget(with(&cap, pb::SetTreeBudgetRequest::default()))
        .await
        .unwrap_err();
    assert_eq!(e.code(), Code::PermissionDenied);
    // Another tree's budget is not its to read: it only ever sees its own.
    let other = mint(&w.shared, "local:o1", "local:other", 1);
    let mut o = SpaceServiceClient::new(channel(&w.shared, "local:o1").await);
    let b = o
        .get_tree_budget(with(&other, pb::GetTreeBudgetRequest::default()))
        .await
        .unwrap()
        .into_inner()
        .budget
        .unwrap();
    assert_eq!(
        (b.root.as_str(), b.spaces, b.max_spaces),
        ("local:other", 1, 16)
    );
}

#[test]
fn a_trees_use_counts_its_children_and_their_size() {
    let w = world();
    let u = super::tree_usage(&w.shared, "local:root").unwrap();
    // a, a1 and b, with no recorded size: the create defaults.
    assert_eq!((u.spaces, u.vcpus, u.memory_mb), (3, 6, 3 * 4096));
    assert_eq!(super::tree_usage(&w.shared, "local:a").unwrap().spaces, 1);
    assert_eq!(
        super::tree_usage(&w.shared, "local:owner-dup")
            .unwrap()
            .spaces,
        0
    );
}

#[test]
fn orphans_are_listed_and_only_provable_ones_will_end() {
    let w = world();
    let spaces = w.shared.runtime.spaces();
    for (id, parent) in [
        ("local:lost", "local:gone"),
        ("local:far", "relay:abcdefgh"),
    ] {
        spaces
            .registry()
            .upsert(
                pb::Space {
                    id: id.into(),
                    name: id.trim_start_matches("local:").into(),
                    ..Default::default()
                },
                Credential::default(),
            )
            .unwrap();
        spaces
            .registry()
            .update_meta(id, |m| {
                m.parent = Some(parent.into());
            })
            .unwrap();
    }
    let mut orphans = super::orphans(&w.shared);
    orphans.sort_by(|a, b| a.space.cmp(&b.space));
    let rows: Vec<(&str, &str, &str)> = orphans
        .iter()
        .map(|o| (o.space.as_str(), o.parent.as_str(), o.state.as_str()))
        .collect();
    assert_eq!(
        rows,
        [
            ("local:far", "relay:abcdefgh", "listed"),
            ("local:lost", "local:gone", "ending"),
        ]
    );
    assert_eq!(
        orphans[1].ends_in_secs,
        super::reaper::GRACE_SECS as i64,
        "the grace starts now"
    );
    // Children whose parents are here are not orphans.
    assert!(orphans.iter().all(|o| !o.space.starts_with("local:a")));
}

/// Marks `space` as an agent home with the given grants.
fn make_home(w: &World, space: &str, scope: super::home::HomeScope) {
    w.shared
        .runtime
        .spaces()
        .registry()
        .update_meta(space, |m| m.labels.extend(scope.to_labels()))
        .unwrap();
}

#[tokio::test]
async fn an_agent_home_lists_only_what_it_was_granted() {
    use super::home::HomeScope;
    let w = world();
    let cap = mint(&w.shared, "local:root", "local:root", 0);
    let ids = |w: &World, cap: String| {
        let shared = w.shared.clone();
        async move {
            let mut c = SpaceServiceClient::new(channel(&shared, "local:root").await);
            let mut ids: Vec<String> = c
                .list_spaces(with(&cap, pb::ListSpacesRequest::default()))
                .await
                .unwrap()
                .into_inner()
                .spaces
                .into_iter()
                .map(|s| s.id)
                .collect();
            ids.sort();
            ids
        }
    };
    // A Space that is no home sees its subtree only (as before).
    assert_eq!(
        ids(&w, cap.clone()).await,
        ["local:a", "local:a1", "local:b"]
    );

    // A new home: its tree and the Space the person @mentioned by name.
    make_home(
        &w,
        "local:root",
        HomeScope {
            is_home: true,
            agent: "claude-code".into(),
            mentions: ["other".to_owned()].into(),
            ..Default::default()
        },
    );
    assert_eq!(
        ids(&w, cap.clone()).await,
        ["local:a", "local:a1", "local:b", "local:other"]
    );

    // Listing all, once the person approved it.
    make_home(
        &w,
        "local:root",
        HomeScope {
            is_home: true,
            list_all: true,
            ..Default::default()
        },
    );
    assert_eq!(ids(&w, cap).await.len(), 7);
}

#[tokio::test]
async fn an_agent_home_uses_a_machine_only_when_granted() {
    use super::home::HomeScope;
    let w = world();
    let scoped = super::api::Scoped {
        shared: w.shared.clone(),
        space: "local:root".into(),
    };
    let claims = super::capability::Claims {
        space: "local:root".into(),
        root: "local:root".into(),
        depth: 0,
        max_depth: 2,
        exp: u64::MAX,
        iat: 0,
        jti: String::new(),
        kid: String::new(),
    };
    let on_host = || pb::CreateSpaceRequest {
        location: "host:my-mac".into(),
        ..Default::default()
    };
    // Not a home: unchanged.
    assert!(scoped.child_request(&claims, on_host()).is_ok());
    // A home that was not given the machine: refused in words the agent can act on.
    make_home(
        &w,
        "local:root",
        HomeScope {
            is_home: true,
            ..Default::default()
        },
    );
    let e = scoped.child_request(&claims, on_host()).unwrap_err();
    assert_eq!(e.code(), Code::PermissionDenied);
    assert!(e.message().contains("my-mac"), "{}", e.message());
    // `auto` and this machine need no grant.
    for loc in ["auto", "local"] {
        let r = pb::CreateSpaceRequest {
            location: loc.into(),
            ..Default::default()
        };
        assert!(scoped.child_request(&claims, r).is_ok(), "{loc}");
    }
    // Granted (or @mentioned).
    make_home(
        &w,
        "local:root",
        HomeScope {
            is_home: true,
            machines: ["my-mac".to_owned()].into(),
            ..Default::default()
        },
    );
    assert!(scoped.child_request(&claims, on_host()).is_ok());
}

#[tokio::test]
async fn a_grant_given_while_the_home_runs_takes_effect_at_once() {
    use super::home::{HomeScope, grants_path};
    let w = world();
    make_home(
        &w,
        "local:root",
        HomeScope {
            is_home: true,
            ..Default::default()
        },
    );
    let cap = mint(&w.shared, "local:root", "local:root", 0);
    let c = SpaceServiceClient::new(channel(&w.shared, "local:root").await);
    let count = |mut c: SpaceServiceClient<Chan>, cap: String| async move {
        c.list_spaces(with(&cap, pb::ListSpacesRequest::default()))
            .await
            .unwrap()
            .into_inner()
            .spaces
            .len()
    };
    assert_eq!(count(c.clone(), cap.clone()).await, 3, "its tree only");
    // The app writes the person's approval outside the home; no restart.
    let file = grants_path(w.shared.runtime.spaces().home_dir());
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, r#"{"local:root":{"list_all":true,"machines":[]}}"#).unwrap();
    assert_eq!(count(c.clone(), cap.clone()).await, 7);
    // Another home's grant does not widen this one.
    std::fs::write(&file, r#"{"local:other":{"list_all":true}}"#).unwrap();
    assert_eq!(count(c, cap).await, 3);
}

#[tokio::test]
async fn bridge_reap_and_reconcile_skip_unchanged_and_deleted_home() {
    let dir = tempfile::tempdir().unwrap();
    let env = dir.path().join("env");
    let home = env.join("home");
    let spaces_home = home.join("spaces");
    std::fs::create_dir_all(&spaces_home).unwrap();
    let runtime = Runtime::new(RuntimeConfig {
        state_dir: Some(home.join("sandboxes")),
        spaces_home: Some(spaces_home.clone()),
        ..Default::default()
    })
    .unwrap();
    let shared = Shared::for_tests(runtime);
    let mut bridges = std::collections::BTreeMap::new();

    // Unchanged empty state does not touch spawn/leases.json.
    super::bridge::reconcile(&shared, &mut bridges);
    super::bridge::reap_runs(&shared);
    super::bridge::write_job_rows(&shared).await;
    super::bridge::reap(&shared);
    assert!(!spaces_home.join("spawn").join("leases.json").exists());

    // Record an in-memory child cost, delete the home, and verify a bridge
    // pass recreates nothing.
    shared.children.as_ref().unwrap().budget.record(
        "local:root",
        "local:child",
        &super::budget::Ask {
            spaces: 1,
            vcpus: 1,
            memory_mb: 512,
            usd_per_hour: 0.1,
        },
        100,
    );
    std::fs::remove_dir_all(&env).unwrap();
    super::bridge::reconcile(&shared, &mut bridges);
    super::bridge::reap_runs(&shared);
    super::bridge::write_job_rows(&shared).await;
    super::bridge::reap(&shared);
    assert!(!env.exists());
}

/// The account's pool as the channel reaches it: runs with who submitted them,
/// jobs numbered across all runs, and a coordinator that (like one from before
/// the check) answers for whatever job it is asked about.
#[derive(Clone, Default)]
struct FakePool(Arc<std::sync::Mutex<PoolState>>);

#[derive(Default)]
struct PoolState {
    /// (run, submitter, job id).
    jobs: Vec<(String, String, i64)>,
    /// Every call: target, method, params.
    calls: Vec<(String, String, serde_json::Value)>,
    /// Answer the next submit with this, after it landed or not.
    fail: Option<(u16, bool)>,
    /// Submits hold here, each until the test says what becomes of it.
    hold: Option<tokio::sync::mpsc::UnboundedSender<Held>>,
    /// What a cancel answers (`None`: 200).
    cancel: Option<u16>,
    /// The state of each run that is not `running`.
    states: std::collections::BTreeMap<String, &'static str>,
    /// The most runs a list holds, whatever was asked for (0: no limit).
    list_max: usize,
    /// No coordinator answers.
    down: bool,
}

/// A submit on its way: send what the pool does with it (see
/// [`PoolState::fail`]; `None`: it takes it).
type Held = tokio::sync::oneshot::Sender<Option<(u16, bool)>>;

impl FakePool {
    fn owners(run: &str) -> Self {
        let p = Self::default();
        p.0.lock()
            .unwrap()
            .jobs
            .push((run.into(), String::new(), 1));
        p
    }

    fn calls(&self, method: &str) -> Vec<serde_json::Value> {
        let g = self.0.lock().unwrap();
        g.calls
            .iter()
            .filter(|(_, m, _)| m == method)
            .map(|(_, _, p)| p.clone())
            .collect()
    }

    fn answer(&self, target: &str, method: &str, p: serde_json::Value) -> (u16, serde_json::Value) {
        use serde_json::json;
        let mut g = self.0.lock().unwrap();
        g.calls.push((target.into(), method.into(), p.clone()));
        let run = p["run"].as_str().unwrap_or_default().to_string();
        let none = || (404, json!({"error": "none"}));
        if g.down {
            return (503, json!({"error": "no coordinator"}));
        }
        let state = |run: &str| g.states.get(run).copied().unwrap_or("running");
        match method {
            "cancel_run" if g.cancel.is_some() => {
                (g.cancel.unwrap_or_default(), json!({"error": "busy"}))
            }
            "submit" => {
                let fail = g.fail.take();
                if let Some((status, false)) = fail {
                    return (status, json!({"error": "no"}));
                }
                let by = p["env"]["CUA_RUN_SUBMITTER"].as_str().unwrap_or_default();
                let existing = g.jobs.iter().any(|j| j.0 == run);
                if !existing {
                    let id = g.jobs.len() as i64 + 1;
                    g.jobs.push((run.clone(), by.into(), id));
                }
                match fail {
                    Some((status, _)) => (status, json!({"error": "lost"})),
                    None => (200, json!({"run": run, "existing": u32::from(existing)})),
                }
            }
            "run" => match g.jobs.iter().find(|j| j.0 == run) {
                Some(j) => (
                    200,
                    json!({"run": j.0, "submitter": j.1, "state": state(&j.0)}),
                ),
                None => none(),
            },
            "job" => match g.jobs.iter().find(|j| Some(j.2) == p["id"].as_i64()) {
                Some(j) => (200, json!({"id": j.2, "run": j.0})),
                None => none(),
            },
            "runs" => {
                // The newest first, as many as asked for (20 unsaid).
                let asked = p["limit"].as_u64().unwrap_or(20) as usize;
                let max = if g.list_max > 0 { g.list_max } else { 1000 };
                let runs: Vec<_> = g
                    .jobs
                    .iter()
                    .rev()
                    .take(asked.min(max))
                    .map(|j| json!({"run": j.0, "state": state(&j.0)}))
                    .collect();
                (200, json!({"runs": runs}))
            }
            _ => (200, json!({"asked": p})),
        }
    }
}

impl crate::extension::DaemonExtension for FakePool {
    fn name(&self) -> &str {
        "fake-pool"
    }
    fn attach(
        &self,
        _: &cua_spaces::Spaces,
        _: &crate::extension::ExtensionContext<'_>,
    ) -> Option<Arc<dyn crate::extension::AttachedExtension>> {
        Some(Arc::new(self.clone()))
    }
}

impl crate::extension::AttachedExtension for FakePool {
    fn pool_request<'a>(
        &'a self,
        target: &'a str,
        method: &'a str,
        params: serde_json::Value,
    ) -> Option<cua_spaces::extension::BoxFuture<'a, (u16, serde_json::Value)>> {
        Some(Box::pin(async move {
            let hold = self.0.lock().unwrap().hold.clone();
            if let Some(hold) = hold.filter(|_| method == "submit") {
                let (tx, rx) = tokio::sync::oneshot::channel();
                hold.send(tx).unwrap();
                let then = rx.await.unwrap();
                self.0.lock().unwrap().fail = then;
            }
            self.answer(target, method, params)
        }))
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// One pool request from inside `local:a`: status and body, or the refusal.
async fn ask(
    w: &World,
    target: &str,
    method: &str,
    params: serde_json::Value,
) -> Result<(u32, serde_json::Value), tonic::Status> {
    let cap = mint(&w.shared, "local:a", "local:root", 1);
    let mut c = SpaceServiceClient::new(channel(&w.shared, "local:a").await);
    let r = c
        .pool_request(with(
            &cap,
            pb::PoolRequestRequest {
                target: target.into(),
                method: method.into(),
                params_json: params.to_string(),
            },
        ))
        .await?
        .into_inner();
    Ok((r.status, serde_json::from_str(&r.body_json).unwrap()))
}

fn ledger(w: &World) -> super::runs::Ledger {
    super::runs::Ledger::load(w.shared.runtime.spaces().home_dir())
}

fn submit(run: &str) -> serde_json::Value {
    serde_json::json!({"run": run, "kind": "container", "command": ["x"]})
}

/// A Space names the owner's run in a submit: it does not become the Space's,
/// and nothing of it can be read or stopped.
#[tokio::test]
async fn a_space_cannot_claim_a_run_that_exists_by_submitting_to_it() {
    let pool = FakePool::owners("p-owner");
    let w = world_with(vec![Arc::new(pool.clone())]);
    let e = ask(&w, "pool", "submit", submit("p-owner"))
        .await
        .unwrap_err();
    assert_eq!(e.code(), Code::AlreadyExists, "{e}");
    assert!(ledger(&w).runs.is_empty(), "nothing is recorded");
    assert!(pool.calls("submit").is_empty(), "nothing is sent");
    for method in ["run", "run_result", "job_output", "jobs", "cancel_run"] {
        let p = serde_json::json!({"run": "p-owner"});
        let e = ask(&w, "pool", method, p).await.unwrap_err();
        assert_eq!(e.code(), Code::NotFound, "{method}: {e}");
    }
    assert!(pool.calls("cancel_run").is_empty());
    // Nor by way of the other coordinator, where the id is free.
    let e = ask(&w, "local", "submit", submit("p-owner"))
        .await
        .unwrap_err();
    assert_eq!(e.code(), Code::InvalidArgument, "{e}");
    assert!(ledger(&w).runs.is_empty());
}

/// Its own run works, with an id it chose or one the daemon made.
#[tokio::test]
async fn a_space_uses_its_own_runs_and_sees_no_others() {
    let pool = FakePool::owners("p-owner");
    let w = world_with(vec![Arc::new(pool.clone())]);
    ask(&w, "pool", "submit", submit("p-mine")).await.unwrap();
    let mut unnamed = submit("");
    unnamed.as_object_mut().unwrap().remove("run");
    let (_, made) = ask(&w, "pool", "submit", unnamed).await.unwrap();
    let made = made["run"].as_str().unwrap().to_string();
    assert!(made.starts_with("p-"), "{made}");
    for run in ["p-mine", &made] {
        assert!(ledger(&w).visible(run, "local:root"));
        let p = serde_json::json!({ "run": run });
        assert_eq!(ask(&w, "pool", "run", p).await.unwrap().0, 200);
    }
    // Sent again (no answer reached the Space): the same run.
    ask(&w, "pool", "submit", submit("p-mine")).await.unwrap();
    let (_, list) = ask(&w, "pool", "runs", serde_json::json!({}))
        .await
        .unwrap();
    let mut runs: Vec<_> = list["runs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["run"].as_str().unwrap().to_string())
        .collect();
    runs.sort();
    let mut want = vec!["p-mine".to_string(), made];
    want.sort();
    assert_eq!(runs, want);
}

/// A job is named beside a run the Space owns: another run's job is refused,
/// even when the coordinator would have answered for it.
#[tokio::test]
async fn a_job_named_beside_an_owned_run_must_be_that_runs() {
    use serde_json::json;
    let pool = FakePool::owners("p-owner"); // its job is 1
    let w = world_with(vec![Arc::new(pool.clone())]);
    ask(&w, "pool", "submit", submit("p-mine")).await.unwrap(); // 2
    ask(&w, "pool", "submit", submit("p-also")).await.unwrap(); // 3
    for method in ["job_output", "run_result"] {
        for job in [1, 3, 99, -1] {
            let e = ask(&w, "pool", method, json!({"run": "p-mine", "job": job}))
                .await
                .unwrap_err();
            assert_eq!(e.code(), Code::NotFound, "{method} {job}: {e}");
        }
        let e = ask(&w, "pool", method, json!({"run": "p-mine", "job": "1"}))
            .await
            .unwrap_err();
        assert_eq!(e.code(), Code::InvalidArgument, "{method}: {e}");
        assert!(pool.calls(method).is_empty(), "{method} reached the pool");
        for ok in [
            json!({"run": "p-mine", "job": 2}),
            json!({"run": "p-mine", "job": 0}),
            json!({"run": "p-mine"}),
        ] {
            assert_eq!(ask(&w, "pool", method, ok).await.unwrap().0, 200);
        }
    }
    // A job by its id alone, the same; and the run goes with it.
    for method in ["job", "cancel_job"] {
        for id in [1, 99] {
            let e = ask(&w, "pool", method, json!({ "id": id }))
                .await
                .unwrap_err();
            assert_eq!(e.code(), Code::NotFound, "{method} {id}: {e}");
        }
        ask(&w, "pool", method, json!({"id": 2})).await.unwrap();
    }
    assert_eq!(
        pool.calls("cancel_job"),
        [json!({"id": 2, "run": "p-mine"})]
    );
}

/// A submit the pool refuses leaves nothing behind; one that got no answer
/// gives the Space nothing until the pool says the run is its own.
#[tokio::test]
async fn a_submit_that_fails_is_not_owned() {
    let pool = FakePool::default();
    let w = world_with(vec![Arc::new(pool.clone())]);
    let fail = |status, landed| pool.0.lock().unwrap().fail = Some((status, landed));
    let run = |id: &str| serde_json::json!({ "run": id });
    for status in [400, 404, 409] {
        fail(status, false);
        let (s, _) = ask(&w, "pool", "submit", submit("p-no")).await.unwrap();
        assert_eq!(s, u32::from(status));
        assert!(ledger(&w).runs.is_empty(), "{status}");
    }
    // No answer, and it never landed. The owner then uses the id.
    fail(503, false);
    ask(&w, "pool", "submit", submit("p-later")).await.unwrap();
    assert!(!ledger(&w).visible("p-later", "local:root"));
    pool.0
        .lock()
        .unwrap()
        .jobs
        .push(("p-later".into(), String::new(), 50));
    for method in ["run", "cancel_run"] {
        let e = ask(&w, "pool", method, run("p-later")).await.unwrap_err();
        assert_eq!(e.code(), Code::NotFound, "{method}: {e}");
    }
    let e = ask(&w, "pool", "submit", submit("p-later"))
        .await
        .unwrap_err();
    assert_eq!(e.code(), Code::AlreadyExists, "{e}");
    assert!(pool.calls("cancel_run").is_empty());
    // No answer, and it did land: the Space's, once asked.
    fail(503, true);
    ask(&w, "pool", "submit", submit("p-lost")).await.unwrap();
    assert!(!ledger(&w).visible("p-lost", "local:root"));
    assert_eq!(ask(&w, "pool", "run", run("p-lost")).await.unwrap().0, 200);
    assert!(ledger(&w).visible("p-lost", "local:root"));
}

/// Two submits of one run at once: the pool refuses one while the other is on
/// its way. The run stays recorded, so it is still the Space's when the other
/// lands without an answer.
#[tokio::test]
async fn a_refused_submit_keeps_the_claim_of_one_still_on_its_way() {
    let pool = FakePool::default();
    let w = world_with(vec![Arc::new(pool.clone())]);
    let (tx, mut held) = tokio::sync::mpsc::unbounded_channel();
    pool.0.lock().unwrap().hold = Some(tx);
    // The second is sent once the first is at the pool.
    let second = async {
        let one = held.recv().await.unwrap();
        let (b, ()) = tokio::join!(ask(&w, "pool", "submit", submit("p-1")), async {
            let other = held.recv().await.unwrap();
            assert_eq!(ledger(&w).runs["p-1"].claims.len(), 2);
            other.send(Some((409, false))).unwrap();
        });
        // The first lands, and its answer is lost.
        let left = ledger(&w).runs.get("p-1").cloned();
        one.send(Some((503, true))).unwrap();
        (b, left)
    };
    let (a, (b, left)) = tokio::join!(ask(&w, "pool", "submit", submit("p-1")), second);
    assert_eq!((a.unwrap().0, b.unwrap().0), (503, 409));
    let left = left.expect("the refused submit took the other's claim");
    assert!(left.pending && left.claims.len() == 1, "{left:?}");
    let run = serde_json::json!({"run": "p-1"});
    assert_eq!(ask(&w, "pool", "run", run).await.unwrap().0, 200);
    assert!(ledger(&w).visible("p-1", "local:root"));
}

/// A Space shows its own window or a child's: always in its own Stream
/// section, whatever `into` says and however it names itself.
#[tokio::test]
async fn a_window_is_never_streamed_into_another_space() {
    use serde_json::json;
    let w = world();
    let a = super::api::Scoped {
        shared: w.shared.clone(),
        space: "local:a".into(),
    };
    for (space, shown) in [
        (json!("self"), "local:a"),
        (json!("local:a"), "local:a"),
        (json!("a"), "local:a"),
        (serde_json::Value::Null, "local:a"),
        (json!("local:a1"), "local:a1"),
    ] {
        for into in ["local:other", "local:b", "desktop"] {
            let mut args = json!({"space": space, "into": into, "app_name": "Safari"});
            if space.is_null() {
                args.as_object_mut().unwrap().remove("space");
            }
            a.scoped_tool_args("stream_space_window", &mut args)
                .unwrap();
            assert_eq!(args["into"], "local:a", "{space} {into}");
            assert_eq!(args["space"], shown, "{space} {into}");
        }
    }
}

/// The Space of a submit that got no answer goes away: the run is canceled
/// when it landed, and an id the owner uses since is left alone.
#[tokio::test]
async fn an_unanswered_submit_of_a_gone_space_cancels_only_its_own_run() {
    let pool = FakePool::default();
    let w = world_with(vec![Arc::new(pool.clone())]);
    for (run, landed) in [("p-lost", true), ("p-later", false)] {
        pool.0.lock().unwrap().fail = Some((503, landed));
        ask(&w, "pool", "submit", submit(run)).await.unwrap();
    }
    pool.0
        .lock()
        .unwrap()
        .jobs
        .push(("p-later".into(), String::new(), 50));
    w.shared
        .runtime
        .spaces()
        .registry()
        .remove("local:a")
        .unwrap();
    super::bridge::reap_runs(&w.shared);
    for _ in 0..200 {
        if ledger(&w).runs.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(ledger(&w).runs.is_empty(), "{:?}", ledger(&w).runs);
    assert_eq!(
        pool.calls("cancel_run"),
        [serde_json::json!({"run": "p-lost"})]
    );
}

/// On the real channel: a Space asks the daemon to copy the owner's files into
/// a child, or a child's files onto the owner's computer. Neither runs.
#[tokio::test]
async fn a_space_cannot_move_the_hosts_files_through_a_child() {
    use serde_json::json;
    let w = world();
    let secret = w._home.path().join("id_rsa");
    std::fs::write(&secret, "secret").unwrap();
    let cap = mint(&w.shared, "local:a", "local:root", 1);
    let mut c = SpaceServiceClient::new(channel(&w.shared, "local:a").await);
    for (tool, args) in [
        ("upload", json!({"space": "local:a1", "path": secret})),
        ("send_file", json!({"space": "local:a1", "path": secret})),
        (
            "download",
            json!({"space": "local:a1", "path": "/x", "dest": w._home.path()}),
        ),
        (
            "agent_start",
            json!({"space": "local:a1", "files": [secret]}),
        ),
        (
            "thread_post",
            json!({"space": "local:a1", "attachments": [secret]}),
        ),
    ] {
        let e = c
            .call_space_tool(with(
                &cap,
                pb::CallSpaceToolRequest {
                    name: tool.into(),
                    arguments_json: args.to_string(),
                },
            ))
            .await
            .unwrap_err();
        assert_eq!(e.code(), Code::PermissionDenied, "{tool}: {e}");
    }
    // An argument nobody reviewed is refused too, on a tool that is allowed.
    let e = c
        .call_space_tool(with(
            &cap,
            pb::CallSpaceToolRequest {
                name: "space_write".into(),
                arguments_json:
                    json!({"space": "local:a1", "path": "/x", "content": "", "from_host": secret})
                        .to_string(),
            },
        ))
        .await
        .unwrap_err();
    assert_eq!(e.code(), Code::InvalidArgument, "{e}");
}

/// The pool answers a cancel with an error: the run still goes on, so it is
/// canceled again, not forgotten.
#[tokio::test]
async fn a_run_the_pool_did_not_cancel_is_canceled_again() {
    let pool = FakePool::default();
    let w = world_with(vec![Arc::new(pool.clone())]);
    ask(&w, "pool", "submit", submit("p-1")).await.unwrap();
    let registry = w.shared.runtime.spaces().registry();
    registry.remove("local:a").unwrap();
    pool.0.lock().unwrap().cancel = Some(503);
    let reaped = async |calls: usize| {
        super::bridge::reap_runs(&w.shared);
        for _ in 0..200 {
            if pool.calls("cancel_run").len() == calls {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(pool.calls("cancel_run").len(), calls);
    };
    reaped(1).await;
    assert!(ledger(&w).runs.contains_key("p-1"), "it still runs");
    pool.0.lock().unwrap().cancel = None;
    reaped(2).await;
    assert!(ledger(&w).runs.is_empty());
}

/// The job rows by run, as the app reads them.
fn job_rows(w: &World) -> std::collections::BTreeMap<String, String> {
    let path = w
        .shared
        .runtime
        .spaces()
        .home_dir()
        .join("spawn/job-rows.json");
    let rows: Vec<super::runs::JobRowOut> =
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    rows.into_iter().map(|r| (r.run, r.state)).collect()
}

/// A run older than the pool's latest twenty keeps the state the pool gives
/// it: one that is over does not come back as waiting for a computer.
#[tokio::test]
async fn a_runs_row_says_what_the_pool_says_however_old_it_is() {
    // The pool lists every run asked for, or never more than twenty.
    for list_max in [0, 20] {
        let pool = FakePool::default();
        pool.0.lock().unwrap().list_max = list_max;
        let w = world_with(vec![Arc::new(pool.clone())]);
        for i in 0..25 {
            ask(&w, "pool", "submit", submit(&format!("p-{i}")))
                .await
                .unwrap();
        }
        pool.0.lock().unwrap().states = [
            ("p-0".into(), "succeeded"),
            ("p-1".into(), "failed"),
            ("p-24".into(), "succeeded"),
        ]
        .into();
        for _ in 0..2 {
            super::bridge::write_job_rows(&w.shared).await;
            let rows = job_rows(&w);
            assert_eq!(rows.len(), 23, "{list_max}: {rows:?}");
            assert!(!rows.contains_key("p-0") && !rows.contains_key("p-24"));
            assert_eq!(rows["p-1"], "failed");
            assert_eq!(rows["p-2"], "running");
        }
        // A run that is over is asked about once.
        let asked = pool.calls("run");
        let times = asked.iter().filter(|p| p["run"] == "p-0").count();
        // (One of them is the submit's own question.)
        assert!(times <= 2, "{times}");
    }
}

/// While no coordinator answers, the rows stay as they were.
#[tokio::test]
async fn a_pool_that_does_not_answer_changes_no_row() {
    let pool = FakePool::default();
    let w = world_with(vec![Arc::new(pool.clone())]);
    for run in ["p-over", "p-runs"] {
        ask(&w, "pool", "submit", submit(run)).await.unwrap();
    }
    pool.0
        .lock()
        .unwrap()
        .states
        .insert("p-over".into(), "succeeded");
    super::bridge::write_job_rows(&w.shared).await;
    let before = job_rows(&w);
    assert_eq!(before.len(), 1);
    assert_eq!(before["p-runs"], "running");
    pool.0.lock().unwrap().down = true;
    super::bridge::write_job_rows(&w.shared).await;
    assert_eq!(job_rows(&w), before);
}

/// Makes the records of the Spaces (their network, place in the tree, grants)
/// unreadable.
fn break_records(w: &World) {
    let path = w.shared.runtime.spaces().registry().meta_path();
    std::fs::write(path, "{\"local:a\":").unwrap();
}

/// A Space whose own record can't be read has unknown rules, not none: it
/// starts nothing until they can be read.
#[tokio::test]
async fn a_space_whose_record_cannot_be_read_starts_nothing() {
    let pool = FakePool::default();
    let w = world_with(vec![Arc::new(pool.clone())]);
    let registry = w.shared.runtime.spaces().registry();
    registry
        .update_meta("local:a", |m| {
            m.network = Some(cua_spaces::network::NetworkSettings::none());
        })
        .unwrap();
    make_home(
        &w,
        "local:a",
        super::home::HomeScope {
            is_home: true,
            ..Default::default()
        },
    );
    let scoped = super::api::Scoped {
        shared: w.shared.clone(),
        space: "local:a".into(),
    };
    let claims = super::capability::Claims {
        space: "local:a".into(),
        root: "local:root".into(),
        depth: 1,
        max_depth: 2,
        exp: u64::MAX,
        iat: 0,
        jti: String::new(),
        kid: String::new(),
    };
    break_records(&w);
    // `auto` leaves this computer with the network the request carries;
    // `host:` needs the person's grant.
    for location in ["auto", "host:my-mac", "local"] {
        let r = scoped.child_request(
            &claims,
            pb::CreateSpaceRequest {
                location: location.into(),
                ..Default::default()
            },
        );
        let e = r.expect_err(location);
        assert_eq!(e.code(), Code::Unavailable, "{location}: {e}");
    }
    // A native job runs outside the Space's network rules.
    let native = serde_json::json!({"run": "p-1", "kind": "machine", "command": ["x"]});
    let e = ask(&w, "pool", "submit", native).await.unwrap_err();
    assert_eq!(e.code(), Code::Unavailable, "{e}");
    assert!(pool.calls("submit").is_empty(), "nothing is sent");
    assert!(ledger(&w).runs.is_empty(), "nothing is recorded");
}

/// What a tree holds can't be counted from records that can't be read: that
/// is not a tree with all its room free.
#[tokio::test]
async fn a_tree_that_cannot_be_counted_has_no_room() {
    let w = world();
    let ask = super::budget::Ask {
        spaces: 1,
        vcpus: 1,
        memory_mb: 512,
        usd_per_hour: 0.0,
    };
    assert!(super::admit(&w.shared, "local:root", ask).is_ok());
    break_records(&w);
    let e = super::admit(&w.shared, "local:root", ask)
        .err()
        .expect("refused");
    assert!(e.message().contains("could not be read"), "{e}");
}

/// Sizes that wrap a sum are past the budget, not free.
#[tokio::test]
async fn an_absurd_size_is_past_the_budget() {
    let w = world();
    let cap = mint(&w.shared, "local:a", "local:root", 1);
    let mut c = SpaceServiceClient::new(channel(&w.shared, "local:a").await);
    for (cpus, memory_mb) in [(u32::MAX, 0), (0, u64::MAX)] {
        let e = c
            .create_space(with(
                &cap,
                pb::CreateSpaceRequest {
                    cpus,
                    memory_mb,
                    ..Default::default()
                },
            ))
            .await
            .unwrap_err();
        assert_eq!(e.code(), Code::ResourceExhausted, "{e}");
        assert!(e.message().contains("this tree") || e.message().contains("the tree has"));
    }
}

/// A child for a cloud whose price is not known is refused before anything is
/// asked of that cloud: it is not priced as if it went on this computer.
#[tokio::test]
async fn a_child_in_a_cloud_without_a_price_is_refused() {
    let w = world();
    let cap = mint(&w.shared, "local:a", "local:root", 1);
    let mut c = SpaceServiceClient::new(channel(&w.shared, "local:a").await);
    let e = c
        .create_space(with(
            &cap,
            pb::CreateSpaceRequest {
                location: "hetzner".into(),
                instance_type: "cx33".into(),
                ..Default::default()
            },
        ))
        .await
        .unwrap_err();
    assert_eq!(e.code(), Code::ResourceExhausted, "{e}");
    assert!(e.message().contains("no machine can take"), "{e}");
}

/// A runtime whose Spaces are names, and whose starts and forks wait for `open`.
struct Engine {
    instances: std::sync::Mutex<std::collections::BTreeSet<String>>,
    /// The ones that were stopped.
    stopped: std::sync::Mutex<std::collections::BTreeSet<String>>,
    /// Forks under way or done.
    forks: std::sync::atomic::AtomicUsize,
    open: tokio::sync::watch::Sender<bool>,
}

impl Engine {
    fn new(open: bool) -> Arc<Self> {
        Arc::new(Self {
            instances: std::sync::Mutex::new(["a".to_owned(), "root".to_owned()].into()),
            stopped: Default::default(),
            forks: Default::default(),
            open: tokio::sync::watch::channel(open).0,
        })
    }

    fn instance(&self, name: &str) -> cua_sandbox_core::LocalInstance {
        self.instances.lock().unwrap().insert(name.into());
        self.stopped.lock().unwrap().remove(name);
        cua_sandbox_core::LocalInstance {
            name: name.into(),
            backend: "qemu".into(),
            status: cua_sandbox_core::InstanceStatus::Running,
            endpoints: cua_sandbox_core::LocalEndpoints {
                host: "127.0.0.1".into(),
                ..Default::default()
            },
        }
    }

    async fn forked(&self, name: &str) -> cua_sandbox_core::LocalInstance {
        self.forks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut open = self.open.subscribe();
        open.wait_for(|o| *o).await.unwrap();
        self.instance(name)
    }
}

#[async_trait::async_trait]
impl cua_sandbox_core::LocalRuntime for Engine {
    fn backend(&self) -> String {
        "qemu".into()
    }
    async fn start(
        &self,
        spec: &cua_sandbox_core::LocalStartSpec,
    ) -> cua_sandbox_core::RuntimeResult<cua_sandbox_core::LocalInstance> {
        let mut open = self.open.subscribe();
        open.wait_for(|o| *o).await.unwrap();
        Ok(self.instance(&spec.name))
    }
    async fn stop(&self, name: &str) -> cua_sandbox_core::RuntimeResult<()> {
        self.stopped.lock().unwrap().insert(name.into());
        Ok(())
    }
    fn power_control(&self, _: &str) -> Option<cua_sandbox_core::PowerControl> {
        Some(cua_sandbox_core::PowerControl::Stop)
    }
    async fn resume(
        &self,
        name: &str,
    ) -> cua_sandbox_core::RuntimeResult<cua_sandbox_core::LocalInstance> {
        Ok(self.instance(name))
    }
    async fn fork(&self, _: &str, new_name: &str) -> cua_sandbox_core::RuntimeResult<()> {
        self.forked(new_name).await;
        Ok(())
    }
    async fn start_fork(
        &self,
        _: &str,
        spec: &cua_sandbox_core::LocalStartSpec,
    ) -> cua_sandbox_core::RuntimeResult<cua_sandbox_core::LocalInstance> {
        Ok(self.forked(&spec.name).await)
    }
    async fn checkpoint_shared(&self, _: &str, _: &str) -> cua_sandbox_core::RuntimeResult<bool> {
        Ok(false)
    }
    async fn list(&self) -> cua_sandbox_core::RuntimeResult<Vec<cua_sandbox_core::LocalSummary>> {
        Ok(vec![])
    }
    async fn status(
        &self,
        name: &str,
    ) -> cua_sandbox_core::RuntimeResult<cua_sandbox_core::InstanceStatus> {
        if self.stopped.lock().unwrap().contains(name) {
            return Ok(cua_sandbox_core::InstanceStatus::Stopped);
        }
        if self.instances.lock().unwrap().contains(name) {
            Ok(cua_sandbox_core::InstanceStatus::Running)
        } else {
            Err(cua_sandbox_core::RuntimeError::NotFound(name.into()))
        }
    }
    async fn delete(&self, name: &str) -> cua_sandbox_core::RuntimeResult<()> {
        self.instances.lock().unwrap().remove(name);
        Ok(())
    }
    async fn endpoints(
        &self,
        name: &str,
    ) -> cua_sandbox_core::RuntimeResult<cua_sandbox_core::LocalEndpoints> {
        Ok(self.instance(name).endpoints)
    }
}

/// The state file of a sandbox `name` of `w`.
fn save_sandbox(w: &World, name: &str, cpus: Option<u32>, memory_mb: Option<u64>, status: &str) {
    w.shared
        .runtime
        .sandboxes()
        .state()
        .save(&cua_sandbox_core::SandboxState::Local(
            cua_sandbox_core::LocalState {
                name: name.into(),
                runtime_type: "qemu".into(),
                host: "127.0.0.1".into(),
                api_port: 1,
                cpu_count: cpus,
                memory_mb,
                status: status.into(),
                created_at: "2026-01-01T00:00:00+00:00".into(),
                extra: [("services".to_string(), serde_json::json!({}))]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
        ))
        .unwrap();
}

/// A world on `engine` whose Space `name` has a sandbox to fork.
fn forkable(engine: &Arc<Engine>, name: &str) -> World {
    let w = world_on(vec![], Some(engine.clone()));
    save_sandbox(&w, name, None, None, "running");
    w
}

/// A stopped child holds no vCPUs and no memory; a suspended one keeps its
/// memory. Both still count as Spaces.
#[test]
fn a_stopped_child_gives_its_room_back() {
    let engine = Engine::new(true);
    let w = world_on(vec![], Some(engine));
    save_sandbox(&w, "a", Some(4), Some(8192), "running");
    save_sandbox(&w, "a1", Some(4), Some(8192), "suspended");
    save_sandbox(&w, "b", Some(4), Some(8192), "stopped");
    let u = super::tree_usage(&w.shared, "local:root").unwrap();
    assert_eq!((u.spaces, u.vcpus, u.memory_mb), (3, 8, 2 * 8192));
}

/// Room a stopped child gave back may be another's by now: it starts again
/// only when it fits, with the children that start with it.
#[tokio::test]
async fn a_stopped_child_starts_only_within_its_trees_budget() {
    let engine = Engine::new(true);
    let w = world_on(vec![], Some(engine.clone()));
    // a and its child a1 are off; b holds 10 of the tree's 16 vCPUs.
    for (name, cpus, status) in [
        ("a", 4, "stopped"),
        ("a1", 4, "stopped"),
        ("b", 10, "running"),
    ] {
        engine.instance(name);
        if status == "stopped" {
            engine.stopped.lock().unwrap().insert(name.into());
        }
        save_sandbox(&w, name, Some(cpus), Some(1024), status);
    }
    let cap = mint(&w.shared, "local:root", "local:root", 0);
    let c = SpaceServiceClient::new(channel(&w.shared, "local:root").await);
    let start = |space: &str| {
        let mut c = c.clone();
        let call = with(
            &cap,
            pb::CallSpaceToolRequest {
                name: "start_space".into(),
                arguments_json: serde_json::json!({ "space": space }).to_string(),
            },
        );
        async move { c.call_space_tool(call).await }
    };
    let state = |id: &str| w.shared.runtime.spaces().power_of(id).1;

    let e = start("a").await.unwrap_err();
    assert_eq!(e.code(), Code::ResourceExhausted, "{e}");
    assert_eq!(
        (state("local:a"), state("local:a1")),
        ("stopped".into(), "stopped".into())
    );

    // The child alone fits, and holds its room once it runs.
    let r = start("local:a1").await.unwrap().into_inner();
    assert!(!r.is_error, "{r:?}");
    assert_eq!(state("local:a1"), "running");
    assert_eq!(
        super::tree_usage(&w.shared, "local:root").unwrap().vcpus,
        14
    );
    let budget = &w.shared.children.as_deref().unwrap().budget;
    assert_eq!(
        budget.reserved("local:root").vcpus,
        0,
        "nothing stays reserved"
    );

    // One that runs needs no room to be started again.
    let r = start("b").await.unwrap().into_inner();
    assert!(!r.is_error, "{r:?}");
}

/// An agent home forks itself: the fork is its child, and not a home with the
/// home's grants.
#[tokio::test]
async fn a_fork_of_an_agent_home_is_no_home() {
    let engine = Engine::new(true);
    let w = forkable(&engine, "root");
    make_home(
        &w,
        "local:root",
        super::home::HomeScope {
            is_home: true,
            agent: "claude-code".into(),
            list_all: true,
            machines: ["studio".to_owned()].into(),
            ..Default::default()
        },
    );
    let cap = mint(&w.shared, "local:root", "local:root", 0);
    let mut c = SpaceServiceClient::new(channel(&w.shared, "local:root").await);
    let fork = c
        .fork_space(with(&cap, pb::ForkSpaceRequest::default()))
        .await
        .unwrap()
        .into_inner()
        .space
        .unwrap();
    let meta = w.shared.runtime.spaces().registry().meta(&fork.id).unwrap();
    assert_eq!(meta.parent.as_deref(), Some("local:root"));
    assert_eq!(
        super::home::HomeScope::from_labels(&meta.labels),
        super::home::HomeScope::default(),
        "{:?}",
        meta.labels
    );
}

/// The Space hangs up while its fork is being made: the fork still ends up as
/// its child, with a lifetime, and holds its room in the budget until then.
#[tokio::test]
async fn a_fork_whose_caller_hangs_up_is_still_adopted() {
    let engine = Engine::new(false);
    let w = forkable(&engine, "a");
    let cap = mint(&w.shared, "local:a", "local:root", 1);
    let mut c = SpaceServiceClient::new(channel(&w.shared, "local:a").await);
    let request = with(
        &cap,
        pb::ForkSpaceRequest {
            name: "kid".into(),
            ..Default::default()
        },
    );
    let call = tokio::spawn(async move { c.fork_space(request).await });
    let budget = &w.shared.children.as_deref().unwrap().budget;
    let wait = async |what: &str, done: &dyn Fn() -> bool| {
        for _ in 0..300 {
            if done() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("{what}");
    };
    wait("the fork began", &|| {
        engine.forks.load(std::sync::atomic::Ordering::SeqCst) > 0
    })
    .await;
    call.abort();
    let _ = call.await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(budget.reserved("local:root").spaces, 1, "still being made");
    engine.open.send_replace(true);
    let spaces = w.shared.runtime.spaces();
    wait("the fork is adopted", &|| {
        spaces
            .registry()
            .meta("local:kid")
            .is_some_and(|m| m.parent.as_deref() == Some("local:a"))
            && spaces.lifetime("local:kid").is_some()
    })
    .await;
    wait("its reservation ends", &|| {
        budget.reserved("local:root").spaces == 0
    })
    .await;
}

/// A child asked for with `wait = false`: the answer comes at once, but the
/// child holds its room in the tree's budget while it is made, and ends up
/// with a parent, a lifetime and its cost like any other.
#[tokio::test]
async fn a_child_made_in_the_background_stays_in_its_trees_budget() {
    let engine = Engine::new(false);
    let w = world_on(vec![], Some(engine.clone()));
    let cap = mint(&w.shared, "local:a", "local:root", 1);
    let mut c = SpaceServiceClient::new(channel(&w.shared, "local:a").await);
    let budget = &w.shared.children.as_deref().unwrap().budget;
    let made = c
        .create_space(with(
            &cap,
            pb::CreateSpaceRequest {
                name: "kid".into(),
                image: "container:ghcr.io/org/tool:1".into(),
                wait: Some(false),
                spacesd: Some(false),
                ..Default::default()
            },
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(made.phase, "starting");
    assert_eq!(made.space.unwrap().id, "local:kid");
    assert_eq!(budget.reserved("local:root").spaces, 1, "still being made");
    engine.open.send_replace(true);
    let spaces = w.shared.runtime.spaces();
    let mut adopted = false;
    for _ in 0..500 {
        adopted = spaces
            .registry()
            .meta("local:kid")
            .is_some_and(|m| m.parent.as_deref() == Some("local:a"))
            && spaces.lifetime("local:kid").is_some()
            && budget.cost("local:kid").is_some()
            && budget.reserved("local:root").spaces == 0;
        if adopted {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(adopted, "a parent, a lifetime, a cost and no reservation");
}

/// Deleting a Space ends its spawn capability, and those of the children
/// that go with it, before the delete answers, however the Space was named.
#[tokio::test]
async fn a_deleted_spaces_capability_ends_with_it() {
    use cua_proto::daemon::v1::space_service_server::SpaceService as _;
    let delete = |space: &str| {
        Request::new(pb::DeleteSpaceRequest {
            space: space.into(),
            keep_children: false,
        })
    };
    let engine = Engine::new(true);
    let w = world_on(vec![], Some(engine));
    let owner = crate::server::Svc(w.shared.clone());
    let live = || w.shared.spawn_authority().unwrap().spaces();
    for (space, root) in [
        ("a", "root"),
        ("a1", "root"),
        ("b", "root"),
        ("o1", "other"),
    ] {
        mint(
            &w.shared,
            &format!("local:{space}"),
            &format!("local:{root}"),
            1,
        );
    }
    owner.delete_space(delete("a")).await.unwrap();
    assert_eq!(live(), ["local:b", "local:o1"]);
    let results = owner
        .delete_spaces(Request::new(pb::DeleteSpacesRequest {
            spaces: vec!["b".into()],
        }))
        .await
        .unwrap()
        .into_inner()
        .results;
    assert!(results[0].ok, "{results:?}");
    assert_eq!(live(), ["local:o1"]);
    owner
        .release_space(Request::new(pb::ReleaseSpaceRequest { space: "o1".into() }))
        .await
        .unwrap();
    assert!(live().is_empty(), "{:?}", live());
}
