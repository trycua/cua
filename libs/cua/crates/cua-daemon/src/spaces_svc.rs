//! `cua.daemon.v1.SpaceService`: a thin adapter over the runtime's
//! [`cua_spaces::Spaces`]. The registry, local provisioning
//! and every MCP tool are `cua-spaces` code; this module only converts
//! messages. Without the `spaces` feature every call is `Unsupported`.

use crate::{
    Error,
    server::{R, Svc, st},
};
use cua_proto::daemon::v1::{self as pb, space_service_server::SpaceService};

/// A create's progress report as the daemon streams it (`CreateSpaceStream`,
/// `CreateSandboxStream`).
pub(crate) fn progress_pb(p: &cua_sandbox_core::progress::Progress) -> pb::CreateSpaceProgress {
    pb::CreateSpaceProgress {
        phase: p.phase.as_str().into(),
        fraction: p.fraction,
        detail: p.detail.clone(),
        bytes_done: p.bytes.map(|b| b.done),
        bytes_total: p.bytes.map(|b| b.total).filter(|t| *t > 0),
        bytes_per_second: p.bytes.and_then(|b| b.per_second),
        space: p.target.clone(),
    }
}

/// The wire word of a guest network (`""` for the default), as a create
/// response says what it applied (`CreateSpaceResponse.network`,
/// `CreateSandboxResponse.network`).
/// `GetSpaceRouteResponse.transport`: what carries the daemon's
/// connection to `space`, or empty when it runs no cua-spacesd.
fn transport_of(space: &cua_spaces::Space) -> String {
    space
        .route()
        .map(|r| r.transport().as_str().to_owned())
        .unwrap_or_default()
}

pub(crate) fn network_word(n: cua_sandbox_core::NetworkMode) -> &'static str {
    match n {
        cua_sandbox_core::NetworkMode::Default => "",
        cua_sandbox_core::NetworkMode::None => "none",
    }
}

#[cfg(feature = "spaces")]
pub(crate) mod imp {
    use super::*;
    use crate::convert::from_dur;
    use crate::passthrough;
    use crate::server::ok;
    use cua_sandbox_core::placement::{Kind, On, Runtime};
    use prost::Message;

    /// The top-level Space of `space`'s tree.
    fn tree_root(spaces: &cua_spaces::Spaces, space: &str) -> Result<String, tonic::Status> {
        let id = spaces.resolve(space).map_err(|e| st(e.into()))?.to_string();
        Ok(crate::children::api::position(spaces, &id).0)
    }

    /// Sets `Space.children` from the setting.
    pub(crate) fn mark_children(spaces: &cua_spaces::Spaces, records: &mut [pb::Space]) {
        let on: std::collections::BTreeSet<String> =
            spaces.children_enabled().into_iter().collect();
        for r in records {
            r.children = on.contains(&r.id);
        }
    }

    /// Why a Space another machine runs cannot have children here.
    fn children_elsewhere() -> tonic::Status {
        tonic::Status::failed_precondition(
            "child Spaces are available for Spaces this computer runs; turn them on \
             on the machine that runs this Space",
        )
    }

    /// Refuses a create that asks for children where they can never be
    /// turned on, before anything is made (and paid for).
    fn check_children_location(on: Option<&On>) -> Result<(), tonic::Status> {
        match on {
            Some(On::Cloud | On::Provider(_) | On::Direct(_) | On::Relay(_)) => {
                Err(children_elsewhere())
            }
            // One of your machines may be this one: known once it is made.
            None | Some(On::Local | On::Host(_) | On::Auto) => Ok(()),
        }
    }

    /// [`turn_on_children`] for a Space this call just made: a failure says
    /// that the Space exists, or nobody would know to use or delete it.
    fn turn_on_children_of_new(
        spaces: &cua_spaces::Spaces,
        space: &mut pb::Space,
    ) -> Result<(), tonic::Status> {
        turn_on_children(spaces, space).map_err(|e| made_without_children(&space.id, &e))
    }

    fn made_without_children(id: &str, e: &tonic::Status) -> tonic::Status {
        tonic::Status::new(
            e.code(),
            format!(
                "{id} was created and is still there, but its child Spaces could not be turned \
                 on: {}",
                e.message()
            ),
        )
    }

    /// Turns children on for `space`: only a Space this computer runs can
    /// hold a channel to it.
    fn turn_on_children(
        spaces: &cua_spaces::Spaces,
        space: &mut pb::Space,
    ) -> Result<(), tonic::Status> {
        if !space.id.starts_with("local:") {
            return Err(children_elsewhere());
        }
        spaces
            .set_children(&space.id, true)
            .map_err(|e| st(e.into()))?;
        space.children = true;
        Ok(())
    }

    async fn record(spaces: &cua_spaces::Spaces, id: &str) -> Result<pb::Space, Error> {
        if let Some(r) = spaces.registry().get(id).map_err(Error::from)? {
            let mut r = [r];
            spaces.fill_records(&mut r);
            let [mut r] = r;
            r.children = spaces.children_on(&r.id);
            // Its sharing and durable name come from the listing (the relay
            // directory), which a stored record does not carry.
            if let Ok(info) = spaces.find(id).await {
                if r.sharing.is_none() {
                    r.sharing = info.sharing.as_ref().map(Into::into);
                }
                if r.durable.is_empty() && !info.durable.is_empty() {
                    r.durable = info.durable.clone();
                    r.name = info.durable;
                }
            }
            return Ok(r);
        }
        let mut r = info_record(&spaces.find(id).await.map_err(Error::from)?);
        r.children = spaces.children_on(&r.id);
        Ok(r)
    }

    /// A relay machine (or any listed Space) as a SpaceService record.
    fn info_record(info: &cua_spaces::SpaceInfo) -> pb::Space {
        pb::Space {
            id: info.id.clone(),
            name: info.name.clone(),
            display_name: info.display_name.clone(),
            spacesd_version: info.spacesd_version.clone(),
            features: info.features.clone(),
            os: info.os.clone(),
            os_name: info.os_name.clone(),
            os_pretty_name: info.os_pretty_name.clone(),
            image: info.image.clone(),
            image_digest: info.image_digest.clone(),
            kind: info.kind.clone(),
            arch: info.arch.clone(),
            services: info.services.clone(),
            added_at: (info.added_at.is_some() && info.created_at_unix > 0).then(|| {
                cua_proto::wkt::Timestamp {
                    seconds: i64::try_from(info.created_at_unix).unwrap_or(0),
                    nanos: 0,
                }
            }),
            host: info.host.clone(),
            host_name: info.host_name.clone(),
            power: info.power.clone(),
            power_state: info.power_state.clone(),
            cloud: info.cloud.clone(),
            cloud_place: info.cloud_place.clone(),
            cloud_delete: info.cloud_delete.clone(),
            durable: info.durable.clone(),
            stop_reason: info.stop_reason.clone(),
            image_config: String::new(),
            labels: info.labels.clone().into_iter().collect(),
            expires_at_unix: i64::try_from(info.expires_at_unix).unwrap_or(0),
            on_expire: info.on_expire.clone(),
            created_at_unix: i64::try_from(info.created_at_unix).unwrap_or(0),
            egress: (!info.egress.is_empty()).then(|| pb::EgressPolicy {
                allow: info.egress.allow.clone(),
                deny: info.egress.deny.clone(),
            }),
            egress_enforced: info
                .egress_enforced
                .map(|e| e.as_str().to_string())
                .unwrap_or_default(),
            clipboard: info.clipboard.as_str().into(),
            volume: info.volume_setting.as_str().into(),
            volumes: info.volumes.iter().map(Into::into).collect(),
            sharing: info.sharing.as_ref().map(Into::into),
            network_settings: info
                .network
                .as_ref()
                .map(|n| cua_spaces::network::to_pb(&n.settings)),
            network_note: info
                .network
                .as_ref()
                .and_then(|n| n.note.clone())
                .unwrap_or_default(),
            network_notice_pending: info.network.as_ref().is_some_and(|n| n.notice_pending),
            parent: info
                .tree
                .as_ref()
                .and_then(|t| t.parent.clone())
                .unwrap_or_default(),
            root: info
                .tree
                .as_ref()
                .and_then(|t| t.root.clone())
                .unwrap_or_default(),
            depth: info.tree.as_ref().map_or(0, |t| t.depth),
            origin: info
                .tree
                .as_ref()
                .map(|t| t.origin.clone())
                .unwrap_or_default(),
            children: false,
            tree_address: info
                .id
                .strip_prefix("local:")
                .and_then(cua_vmm::tree::address_by_name)
                .map(|a| a.to_string())
                .unwrap_or_default(),
        }
    }

    fn named_volume(v: &serde_json::Value) -> pb::NamedVolume {
        pb::NamedVolume {
            name: v["name"].as_str().unwrap_or_default().to_string(),
            mounted_in: v["mounted_in"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|s| s.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    fn opt(s: String) -> Option<String> {
        (!s.is_empty()).then_some(s)
    }

    /// A `CreateSpaceRequest` as the runtime's create options.
    fn create_args(r: pb::CreateSpaceRequest) -> Result<cua_spaces::SpaceCreate, tonic::Status> {
        let on = opt(r.location)
            .map(|l| On::parse(&l))
            .transpose()
            .map_err(|e| st(e.into()))?;
        let kind = Kind::parse(&r.kind).map_err(|e| st(e.into()))?;
        let runtime = Runtime::parse(&r.runtime).map_err(|e| st(e.into()))?;
        Ok(cua_spaces::SpaceCreate {
            image: opt(r.image),
            on,
            kind,
            runtime,
            name: opt(r.name),
            cpus: (r.cpus > 0).then_some(r.cpus),
            memory_mb: (r.memory_mb > 0).then_some(r.memory_mb),
            disk_gb: (r.disk_gb > 0).then_some(r.disk_gb),
            timeout: r.timeout.as_ref().map(from_dur),
            wait: r.wait,
            reuse: r.reuse,
            command: (!r.command.is_empty()).then_some(r.command),
            env: r.env.into_iter().collect(),
            services: ports(r.services).map_err(st)?,
            spacesd: r.spacesd,
            env_token: None,
            progress: None,
            create_id: opt(r.create_id),
            gpu: opt(r.gpu),
            durable: r.durable,
            // Host directories are for this machine's own job runner, never
            // a caller's to ask for.
            mounts: Vec::new(),
            headless: r.headless,
            forkable: r.forkable,
            keep_files: cua_sandbox_core::parse_files(&r.files)
                .map_err(tonic::Status::invalid_argument)?,
            volumes: r.volumes.into_iter().map(Into::into).collect(),
            network: cua_sandbox_core::NetworkMode::parse(&r.network)
                .map_err(|e| tonic::Status::invalid_argument(e.to_string()))?,
            labels: r.labels.into_iter().collect(),
            instance_type: opt(r.instance_type),
            region: opt(r.region),
            // A tree of another computer is joined only through a host create.
            tree: None,
            egress: r
                .egress
                .map(|e| cua_spaces::egress::EgressPolicy {
                    allow: e.allow,
                    deny: e.deny,
                })
                .unwrap_or_default(),
            network_settings: r
                .network_settings
                .as_ref()
                .map(cua_spaces::network::from_pb)
                .transpose()
                .map_err(|e| st(e.into()))?,
            parent: opt(r.parent),
            widen: r.widen,
            // Opting out travels as the `cua.relay=off` label.
            relay: None,
            // Only a host create for another account sets these.
            create_new: false,
            public_image: false,
        })
    }

    /// A build event as the daemon streams it.
    fn build_progress_pb(e: &cua_spaces::build::BuildEvent) -> pb::BuildProgress {
        use cua_spaces::build::BuildEvent as E;
        let mut p = pb::BuildProgress::default();
        match e {
            E::Note { text } => {
                p.event = "note".into();
                p.text = text.clone();
            }
            E::Step {
                index,
                total,
                text,
                cached,
            } => {
                p.event = "step".into();
                p.index = *index;
                p.total = *total;
                p.text = text.clone();
                p.cached = *cached;
            }
            E::Output { index, line } => {
                p.event = "output".into();
                p.index = *index;
                p.text = line.clone();
            }
            E::StepDone {
                index,
                seconds,
                checkpoint,
            } => {
                p.event = "step_done".into();
                p.index = *index;
                p.seconds = *seconds;
                p.checkpoint = checkpoint.clone().unwrap_or_default();
            }
            E::Finished { cached, seconds } => {
                p.event = "finished".into();
                p.cached = *cached;
                p.seconds = *seconds;
            }
        }
        p
    }

    fn build_result_pb(b: cua_spaces::build::BuildResult) -> pb::BuildResult {
        pb::BuildResult {
            checkpoint: b.checkpoint,
            tag: b.tag.unwrap_or_default(),
            key: b.key,
            cached: b.cached,
            steps: b
                .steps
                .into_iter()
                .map(|s| pb::BuildStepResult {
                    index: s.index,
                    text: s.text,
                    cached: s.cached,
                    seconds: s.seconds,
                    checkpoint: s.checkpoint.unwrap_or_default(),
                })
                .collect(),
            config_json: serde_json::to_string(&b.config).unwrap_or_default(),
            seconds: b.seconds,
        }
    }

    /// A runtime's GPU options, as the wire sends them.
    pub(crate) fn gpu_support_pb(g: cua_sandbox_core::gpu::GpuSupport) -> pb::GpuSupport {
        pb::GpuSupport {
            runtime: g.runtime,
            options: g
                .options
                .into_iter()
                .map(|o| pb::GpuOption {
                    id: o.id,
                    label: o.label,
                    experimental: o.experimental,
                    supported: o.supported,
                    reason: o.reason,
                    learn_more: o.learn_more.unwrap_or_default(),
                    usd_per_hour: o.usd_per_hour,
                })
                .collect(),
            reason: g.reason,
        }
    }

    /// What a create returned, as the wire response, with the guest
    /// network it applied (`network`): a client checks it, since a daemon
    /// that predates `network` never reads it and answers without it.
    async fn create_response(
        spaces: &cua_spaces::Spaces,
        created: cua_spaces::SpaceCreated,
        network: cua_sandbox_core::NetworkMode,
    ) -> Result<pb::CreateSpaceResponse, tonic::Status> {
        let network = network_word(network).to_string();
        Ok(match created {
            cua_spaces::SpaceCreated::Ready { info, reused } => pb::CreateSpaceResponse {
                space: Some(record(spaces, &info.id).await.map_err(st)?),
                phase: "ready".into(),
                reused,
                // A reused Space was not made by this create.
                network: if reused { String::new() } else { network },
            },
            cua_spaces::SpaceCreated::Starting(p) => pb::CreateSpaceResponse {
                space: Some(pb::Space {
                    id: p.id,
                    ..Default::default()
                }),
                phase: p.phase.into(),
                reused: false,
                network,
            },
        })
    }

    /// Wire service ports (`uint32`) to guest ports.
    fn ports(
        m: std::collections::HashMap<String, u32>,
    ) -> Result<std::collections::BTreeMap<String, u16>, Error> {
        m.into_iter()
            .map(|(k, v)| {
                u16::try_from(v)
                    .ok()
                    .filter(|p| *p > 0)
                    .map(|p| (k.clone(), p))
                    .ok_or_else(|| Error::InvalidArgument(format!("service {k}: bad port {v}")))
            })
            .collect()
    }

    #[test]
    fn a_new_space_without_its_children_is_named() {
        let e = made_without_children("host:mini/dev", &children_elsewhere());
        assert_eq!(e.code(), tonic::Code::FailedPrecondition);
        assert!(e.message().starts_with("host:mini/dev was created"), "{e}");
    }

    impl Svc {
        fn spaces(&self) -> &cua_spaces::Spaces {
            self.rt().spaces()
        }

        /// The Spaces MCP server, with the Keyvault broker wired into
        /// `teleport_app` when the daemon hosts one.
        fn mcp(&self) -> cua_spaces::mcp::McpServer {
            let server = cua_spaces::mcp::McpServer::new(self.spaces().clone());
            match self.rt().session_broker() {
                Some(broker) => server.with_session_broker(broker),
                None => server,
            }
        }

        /// The id of `space`, asked before it is deleted: nothing knows its
        /// name afterwards. A sandbox no record names keeps its own.
        fn id_of(&self, space: &str) -> String {
            match self.spaces().resolve(space) {
                Ok(id) => id.to_string(),
                Err(_) => space.to_owned(),
            }
        }

        /// Ends what this daemon holds for a Space that was deleted: the
        /// connection an exec or a call cached (a new Space of the same name
        /// must not reach the deleted one), its port forwards and its spawn
        /// capability.
        async fn ended(&self, id: &str) {
            self.rt().detach(id).await;
            if let Some(a) = self.0.spawn_authority() {
                a.revoke(id);
            }
        }
    }

    #[tonic::async_trait]
    impl SpaceService for Svc {
        async fn add_space(
            &self,
            req: tonic::Request<pb::AddSpaceRequest>,
        ) -> R<pb::AddSpaceResponse> {
            let r = req.into_inner();
            let info = self
                .spaces()
                .add_with_service(&r.url, opt(r.token), opt(r.name), opt(r.service))
                .await
                .map_err(|e| st(e.into()))?;
            ok(pb::AddSpaceResponse {
                space: Some(record(self.spaces(), &info.id).await.map_err(st)?),
            })
        }

        async fn list_spaces(
            &self,
            req: tonic::Request<pb::ListSpacesRequest>,
        ) -> R<pb::ListSpacesResponse> {
            let known_now = req.into_inner().known_now;
            let mut spaces = self.spaces().registry().list().map_err(|e| st(e.into()))?;
            for s in &mut spaces {
                (s.power, s.power_state) = self.spaces().power_of(&s.id);
                s.stop_reason = self.spaces().stop_reason_of(&s.id);
            }
            self.spaces().fill_records(&mut spaces);
            // Plus the signed-in account's relay machines: refreshed, or
            // (`known_now`) as far as they answered, never holding up this
            // machine's own Spaces.
            let (others, progress, creating) = if known_now {
                let l = self
                    .spaces()
                    .list_known(cua_spaces::LIST_WAIT)
                    .await
                    .map_err(|e| st(e.into()))?;
                (l.spaces, l.progress, l.creating)
            } else {
                let all = self.spaces().list_all().await.map_err(|e| st(e.into()))?;
                (all, cua_spaces::ListProgress::default(), Vec::new())
            };
            for info in others {
                if let Some(s) = spaces.iter_mut().find(|s| s.id == info.id) {
                    // A Space this computer provides shows its name on the
                    // relay (renamed from another device).
                    s.display_name = info.display_name;
                    // What only the listing knows about a stored Space: who it
                    // is shared with, and its durable name.
                    if s.sharing.is_none() {
                        s.sharing = info.sharing.as_ref().map(Into::into);
                    }
                    if s.durable.is_empty() && !info.durable.is_empty() {
                        s.durable = info.durable.clone();
                        s.name = info.durable;
                    }
                } else if matches!(
                    info.provider,
                    cua_spaces::Provider::Relay | cua_spaces::Provider::Local
                ) {
                    spaces.push(info_record(&info));
                }
            }
            mark_children(self.spaces(), &mut spaces);
            ok(pb::ListSpacesResponse {
                spaces,
                incomplete: progress.incomplete,
                reaching: progress.reaching,
                stale: progress.stale,
                notice: progress.notice,
                creating: creating
                    .into_iter()
                    .map(|c| pb::CreatingSpace {
                        machine_id: c.machine_id,
                        machine_name: c.machine_name,
                        name: c.name,
                        os: c.os,
                        phase: c.phase,
                        percent: u32::from(c.percent),
                        updated_at_ms: c.updated_at_ms,
                    })
                    .collect(),
            })
        }

        async fn list_volumes(
            &self,
            _: tonic::Request<pb::ListVolumesRequest>,
        ) -> R<pb::ListVolumesResponse> {
            let v = self
                .spaces()
                .call_extension("Cua Volume", "volumes.list", serde_json::json!({}))
                .await
                .map_err(|e| st(e.into()))?;
            ok(pb::ListVolumesResponse {
                volumes: v["volumes"]
                    .as_array()
                    .map(|a| a.iter().map(named_volume).collect())
                    .unwrap_or_default(),
            })
        }

        async fn create_volume(
            &self,
            req: tonic::Request<pb::CreateVolumeRequest>,
        ) -> R<pb::CreateVolumeResponse> {
            let name = req.into_inner().name;
            self.spaces()
                .call_extension(
                    "Cua Volume",
                    "volumes.create",
                    serde_json::json!({ "name": name }),
                )
                .await
                .map_err(|e| st(e.into()))?;
            ok(pb::CreateVolumeResponse {
                volume: Some(pb::NamedVolume {
                    name,
                    mounted_in: vec![],
                }),
            })
        }

        async fn delete_volume(
            &self,
            req: tonic::Request<pb::DeleteVolumeRequest>,
        ) -> R<pb::DeleteVolumeResponse> {
            let r = req.into_inner();
            let v = self
                .spaces()
                .call_extension(
                    "Cua Volume",
                    "volumes.delete",
                    serde_json::json!({ "name": r.name, "force": r.force }),
                )
                .await
                .map_err(|e| st(e.into()))?;
            ok(pb::DeleteVolumeResponse {
                files: v["files"].as_u64().unwrap_or(0),
            })
        }

        async fn fork_space(
            &self,
            req: tonic::Request<pb::ForkSpaceRequest>,
        ) -> R<pb::ForkSpaceResponse> {
            let r = req.into_inner();
            let info = self
                .spaces()
                .fork_local(&r.source, opt(r.name))
                .await
                .map_err(|e| st(e.into()))?;
            ok(pb::ForkSpaceResponse {
                space: Some(record(self.spaces(), &info.id).await.map_err(st)?),
            })
        }

        type BuildSpaceStream = std::pin::Pin<
            Box<
                dyn tokio_stream::Stream<
                        Item = std::result::Result<pb::BuildSpaceResponse, tonic::Status>,
                    > + Send,
            >,
        >;

        async fn build_space(
            &self,
            req: tonic::Request<pb::BuildSpaceRequest>,
        ) -> R<Self::BuildSpaceStream> {
            use pb::build_space_response::Event;
            let r = req.into_inner();
            let steps: Vec<cua_spaces::build::BuildStep> = if r.steps_json.trim().is_empty() {
                vec![]
            } else {
                serde_json::from_str(&r.steps_json)
                    .map_err(|e| st(Error::InvalidArgument(format!("steps_json: {e}"))))?
            };
            let kind = Kind::parse(&r.kind).map_err(|e| st(e.into()))?;
            let on = opt(r.location)
                .map(|l| On::parse(&l))
                .transpose()
                .map_err(|e| st(e.into()))?;
            // Bounded: a slow reader drops output lines, never the result
            // (which goes out on the same channel after every report).
            let (tx, rx) = tokio::sync::mpsc::channel(256);
            let progress = tx.clone();
            let sink: cua_spaces::build::BuildSink = std::sync::Arc::new(move |e| {
                let _ = progress.try_send(Ok(pb::BuildSpaceResponse {
                    event: Some(Event::Progress(build_progress_pb(e))),
                }));
            });
            let options = cua_spaces::build::BuildOptions {
                recipe: None,
                dockerfile: opt(r.dockerfile),
                context_dir: opt(r.context_dir).map(std::path::PathBuf::from),
                base: opt(r.base),
                steps,
                build_args: r.build_args.into_iter().collect(),
                tag: opt(r.tag),
                kind,
                on,
                cpus: (r.cpus > 0).then_some(r.cpus),
                memory_mb: (r.memory_mb > 0).then_some(r.memory_mb),
                headless: r.headless,
                no_cache: r.no_cache,
                step_timeout: r.step_timeout.as_ref().map(from_dur),
                progress: Some(sink),
            };
            let spaces = self.spaces().clone();
            tokio::spawn(async move {
                let result = match spaces.build(options).await {
                    Ok(b) => Ok(pb::BuildSpaceResponse {
                        event: Some(Event::Result(build_result_pb(b))),
                    }),
                    Err(e) => Err(st(e.into())),
                };
                let _ = tx.send(result).await;
            });
            ok(Box::pin(tokio_stream::wrappers::ReceiverStream::new(rx)))
        }

        async fn list_builds(
            &self,
            _: tonic::Request<pb::ListBuildsRequest>,
        ) -> R<pb::ListBuildsResponse> {
            let builds = self.spaces().builds().map_err(|e| st(e.into()))?;
            ok(pb::ListBuildsResponse {
                builds: builds
                    .into_iter()
                    .map(|b| pb::BuildInfo {
                        checkpoint: b.checkpoint,
                        key: b.key,
                        tags: b.tags,
                        base: b.base,
                        layers: b.layers,
                        created_at: b.created_at,
                        config_json: serde_json::to_string(&b.config).unwrap_or_default(),
                    })
                    .collect(),
            })
        }

        async fn delete_build(
            &self,
            req: tonic::Request<pb::DeleteBuildRequest>,
        ) -> R<pb::DeleteBuildResponse> {
            let deleted = self
                .spaces()
                .delete_build(&req.into_inner().build)
                .await
                .map_err(|e| st(e.into()))?;
            ok(pb::DeleteBuildResponse { deleted })
        }

        async fn remove_space(
            &self,
            req: tonic::Request<pb::RemoveSpaceRequest>,
        ) -> R<pb::RemoveSpaceResponse> {
            self.spaces()
                .remove(&req.into_inner().id)
                .await
                .map_err(|e| st(e.into()))?;
            ok(pb::RemoveSpaceResponse {})
        }

        async fn resolve_space(
            &self,
            req: tonic::Request<pb::ResolveSpaceRequest>,
        ) -> R<pb::ResolveSpaceResponse> {
            let id = self
                .spaces()
                .resolve(&req.into_inner().space)
                .map_err(|e| st(e.into()))?;
            ok(pb::ResolveSpaceResponse {
                space: Some(record(self.spaces(), &id.to_string()).await.map_err(st)?),
            })
        }

        async fn provision_local_space(
            &self,
            req: tonic::Request<pb::ProvisionLocalSpaceRequest>,
        ) -> R<pb::ProvisionLocalSpaceResponse> {
            let r = req.into_inner();
            let info = self
                .spaces()
                .create(cua_spaces::SpaceCreate {
                    on: Some(On::Local),
                    image: opt(r.image),
                    name: opt(r.name),
                    cpus: (r.cpus > 0).then_some(r.cpus),
                    memory_mb: (r.memory_mb > 0).then_some(r.memory_mb),
                    timeout: r.timeout.as_ref().map(from_dur),
                    command: (!r.command.is_empty()).then_some(r.command),
                    env: r.env.into_iter().collect(),
                    services: ports(r.services).map_err(st)?,
                    spacesd: r.spacesd,
                    ..Default::default()
                })
                .await
                .map_err(|e| st(e.into()))?
                .ready()
                .map_err(|p| st(Error::Internal(format!("{} is still starting", p.id))))?;
            ok(pb::ProvisionLocalSpaceResponse {
                space: Some(record(self.spaces(), &info.id).await.map_err(st)?),
            })
        }

        async fn release_space(
            &self,
            req: tonic::Request<pb::ReleaseSpaceRequest>,
        ) -> R<pb::ReleaseSpaceResponse> {
            let space = req.into_inner().space;
            let id = self.id_of(&space);
            let message = self
                .spaces()
                .delete(&space)
                .await
                .map_err(|e| st(e.into()))?;
            self.ended(&id).await;
            ok(pb::ReleaseSpaceResponse { message })
        }

        async fn create_space(
            &self,
            req: tonic::Request<pb::CreateSpaceRequest>,
        ) -> R<pb::CreateSpaceResponse> {
            let r = req.into_inner();
            let children = r.children.unwrap_or(false);
            let create = create_args(r)?;
            if children {
                check_children_location(create.on.as_ref())?;
            }
            let network = create.network;
            let created = self
                .spaces()
                .create(create)
                .await
                .map_err(|e| st(e.into()))?;
            let mut resp = create_response(self.spaces(), created, network).await?;
            if children && let Some(s) = resp.space.as_mut() {
                turn_on_children_of_new(self.spaces(), s)?;
            }
            ok(resp)
        }

        type CreateSpaceStreamStream = std::pin::Pin<
            Box<
                dyn tokio_stream::Stream<
                        Item = std::result::Result<pb::CreateSpaceStreamResponse, tonic::Status>,
                    > + Send,
            >,
        >;

        async fn create_space_stream(
            &self,
            req: tonic::Request<pb::CreateSpaceStreamRequest>,
        ) -> R<Self::CreateSpaceStreamStream> {
            use pb::create_space_stream_response::Event;
            let mut r = req.into_inner().create.unwrap_or_default();
            // The stream runs until the Space is ready.
            r.wait = Some(true);
            let children = r.children.unwrap_or(false);
            let mut create = create_args(r)?;
            if children {
                check_children_location(create.on.as_ref())?;
            }
            // Bounded: a slow reader drops progress, never the result (which
            // goes out on the same channel after every report).
            let (tx, rx) = tokio::sync::mpsc::channel(64);
            let progress = tx.clone();
            create.progress = Some(cua_spaces::ProgressSink::new(move |p| {
                let _ = progress.try_send(Ok(pb::CreateSpaceStreamResponse {
                    event: Some(Event::Progress(super::progress_pb(p))),
                }));
            }));
            let spaces = self.spaces().clone();
            let network = create.network;
            tokio::spawn(async move {
                let result = match spaces.create(create).await {
                    Ok(created) => match create_response(&spaces, created, network).await {
                        Ok(mut r) => {
                            let on = match r.space.as_mut() {
                                Some(s) if children => turn_on_children_of_new(&spaces, s),
                                _ => Ok(()),
                            };
                            on.map(|()| pb::CreateSpaceStreamResponse {
                                event: Some(Event::Result(r)),
                            })
                        }
                        Err(e) => Err(e),
                    },
                    Err(e) => Err(st(e.into())),
                };
                let _ = tx.send(result).await;
            });
            ok(Box::pin(tokio_stream::wrappers::ReceiverStream::new(rx)))
        }

        async fn cancel_create_space(
            &self,
            req: tonic::Request<pb::CancelCreateSpaceRequest>,
        ) -> R<pb::CancelCreateSpaceResponse> {
            let o = self
                .spaces()
                .cancel_create(&req.into_inner().space)
                .await
                .map_err(|e| st(e.into()))?;
            ok(pb::CancelCreateSpaceResponse {
                id: o.id,
                state: o.state.as_str().into(),
                message: o.message,
            })
        }

        async fn get_gpu_support(
            &self,
            req: tonic::Request<pb::GetGpuSupportRequest>,
        ) -> R<pb::GetGpuSupportResponse> {
            let location = req.into_inner().location;
            let on = if location.trim().is_empty() {
                On::Local
            } else {
                On::parse(&location).map_err(|e| st(e.into()))?
            };
            let runtimes = self
                .spaces()
                .gpu_support(&on)
                .await
                .into_iter()
                .map(gpu_support_pb)
                .collect();
            ok(pb::GetGpuSupportResponse { runtimes })
        }

        async fn set_space_lifetime(
            &self,
            req: tonic::Request<pb::SetSpaceLifetimeRequest>,
        ) -> R<pb::SetSpaceLifetimeResponse> {
            let r = req.into_inner();
            let d = r
                .duration
                .as_ref()
                .map(crate::convert::from_dur)
                .unwrap_or_default();
            let action = if r.on_expire.is_empty() {
                None
            } else {
                Some(
                    cua_sandbox_core::LocalExpiry::parse(&r.on_expire).ok_or_else(|| {
                        tonic::Status::invalid_argument(format!(
                            "on_expire {:?}: expected \"delete\" or \"suspend\"",
                            r.on_expire
                        ))
                    })?,
                )
            };
            let at = self
                .spaces()
                .set_lifetime(&r.space, d, action)
                .map_err(|e| st(e.into()))?;
            ok(pb::SetSpaceLifetimeResponse {
                expires_at: Some(crate::convert::ts(at)),
            })
        }

        async fn set_space_egress(
            &self,
            req: tonic::Request<pb::SetSpaceEgressRequest>,
        ) -> R<pb::SetSpaceEgressResponse> {
            let r = req.into_inner();
            let policy = r
                .egress
                .map(|e| cua_spaces::egress::EgressPolicy {
                    allow: e.allow,
                    deny: e.deny,
                })
                .unwrap_or_default();
            self.spaces()
                .set_egress(&r.space, &policy)
                .await
                .map_err(|e| st(e.into()))?;
            ok(pb::SetSpaceEgressResponse {})
        }

        async fn get_space_network(
            &self,
            req: tonic::Request<pb::GetSpaceNetworkRequest>,
        ) -> R<pb::GetSpaceNetworkResponse> {
            let r = req.into_inner();
            let info = self
                .spaces()
                .network_info(&r.space)
                .await
                .map_err(|e| st(e.into()))?;
            if r.ack_notice {
                self.spaces()
                    .ack_network_notice(&r.space)
                    .map_err(|e| st(e.into()))?;
            }
            ok(pb::GetSpaceNetworkResponse {
                network: Some(cua_spaces::network::info_to_pb(&info)),
            })
        }

        async fn get_space_network_log(
            &self,
            req: tonic::Request<pb::GetSpaceNetworkLogRequest>,
        ) -> R<pb::GetSpaceNetworkLogResponse> {
            let r = req.into_inner();
            let events = self
                .spaces()
                .network_events(&r.space)
                .await
                .map_err(|e| st(e.into()))?;
            ok(pb::GetSpaceNetworkLogResponse {
                events: events
                    .into_iter()
                    .map(|e| pb::NetworkEvent {
                        reason: e.reason,
                        dst: e.dst,
                        proto: e.proto.unwrap_or_default(),
                        count: e.count,
                        last_unix: e.last_unix.unwrap_or(0),
                    })
                    .collect(),
            })
        }

        async fn set_space_network(
            &self,
            req: tonic::Request<pb::SetSpaceNetworkRequest>,
        ) -> R<pb::SetSpaceNetworkResponse> {
            let r = req.into_inner();
            let settings = cua_spaces::network::from_pb(&r.settings.unwrap_or_default())
                .map_err(|e| st(e.into()))?;
            let applied = self
                .spaces()
                .set_network(&r.space, &settings, r.widen, r.tree)
                .await
                .map_err(|e| st(e.into()))?;
            let info = self
                .spaces()
                .network_info(&r.space)
                .await
                .map_err(|e| st(e.into()))?;
            ok(pb::SetSpaceNetworkResponse {
                applied: match applied {
                    cua_vmm::network::Applied::Now => "now",
                    cua_vmm::network::Applied::NextStart => "next_start",
                }
                .into(),
                network: Some(cua_spaces::network::info_to_pb(&info)),
            })
        }

        async fn set_space_clipboard(
            &self,
            req: tonic::Request<pb::SetSpaceClipboardRequest>,
        ) -> R<pb::SetSpaceClipboardResponse> {
            let r = req.into_inner();
            let setting: cua_spaces::clipboard::ClipboardSetting = r
                .clipboard
                .parse()
                .map_err(|e: cua_spaces::Error| st(e.into()))?;
            self.spaces()
                .set_clipboard(&r.space, setting)
                .map_err(|e| st(e.into()))?;
            ok(pb::SetSpaceClipboardResponse {})
        }

        async fn set_space_volume(
            &self,
            req: tonic::Request<pb::SetSpaceVolumeRequest>,
        ) -> R<pb::SetSpaceVolumeResponse> {
            let r = req.into_inner();
            let setting =
                cua_spaces::registry::VolumeSetting::parse(&r.volume).map_err(|e| st(e.into()))?;
            self.spaces()
                .set_volume_setting(&r.space, setting)
                .await
                .map_err(|e| st(e.into()))?;
            ok(pb::SetSpaceVolumeResponse {})
        }

        async fn get_tree_budget(
            &self,
            req: tonic::Request<pb::GetTreeBudgetRequest>,
        ) -> R<pb::GetTreeBudgetResponse> {
            let root = tree_root(self.spaces(), &req.into_inner().space)?;
            ok(pb::GetTreeBudgetResponse {
                budget: Some(crate::children::api::tree_budget(&self.0, &root)),
            })
        }

        async fn set_tree_budget(
            &self,
            req: tonic::Request<pb::SetTreeBudgetRequest>,
        ) -> R<pb::SetTreeBudgetResponse> {
            let r = req.into_inner();
            let root = tree_root(self.spaces(), &r.space)?;
            let l = r.limits.unwrap_or_default();
            for (what, v) in [("usd_per_hour", l.usd_per_hour), ("usd_total", l.usd_total)] {
                if v.is_some_and(|v| !v.is_finite() || v < 0.0) {
                    return Err(tonic::Status::invalid_argument(format!(
                        "{what} must be a number of dollars, 0 or more"
                    )));
                }
            }
            let budget = crate::children::budget::Budget {
                max_spaces: l.max_spaces,
                max_vcpus: l.max_vcpus,
                max_memory_mb: l.max_memory_mb,
                usd_per_hour: l.usd_per_hour,
                usd_total: l.usd_total,
            };
            let Some(c) = self.0.children.as_deref() else {
                return Err(tonic::Status::failed_precondition(
                    "child Spaces are unavailable in this daemon",
                ));
            };
            c.budget
                .set_budget(&root, budget)
                .map_err(|e| tonic::Status::internal(format!("save the budget: {e}")))?;
            ok(pb::SetTreeBudgetResponse {
                budget: Some(crate::children::api::tree_budget(&self.0, &root)),
            })
        }

        async fn list_stream_windows(
            &self,
            req: tonic::Request<pb::ListStreamWindowsRequest>,
        ) -> R<pb::ListStreamWindowsResponse> {
            let rows = self.spaces().stream_windows(&req.into_inner().space).await;
            ok(pb::ListStreamWindowsResponse {
                windows: rows
                    .into_iter()
                    .map(|w| pb::StreamWindow {
                        window_id: w.window_id,
                        title: w.title,
                        app_name: w.app_name,
                        app_id: w.app_id,
                        pid: w.pid,
                        origin: w.origin.map(|o| pb::StreamOrigin {
                            space_id: o.space_id,
                            name: o.name,
                            os: o.os,
                            window_id: o.window_id,
                        }),
                    })
                    .collect(),
            })
        }

        async fn open_stream_entry(
            &self,
            req: tonic::Request<pb::OpenStreamEntryRequest>,
        ) -> R<pb::OpenStreamEntryResponse> {
            let r = req.into_inner();
            let options = cua_spaces::stream::StreamOptions {
                max_fps: r.max_fps,
                ticket_ttl: (r.ticket_ttl_seconds > 0)
                    .then(|| std::time::Duration::from_secs(r.ticket_ttl_seconds as u64)),
                ..Default::default()
            };
            let decided = self
                .spaces()
                .resolve_stream_entry(&r.window_id)
                .await
                .map_err(|e| st(e.into()))?;
            // The client opens the stream itself: straight from the origin
            // with its own handle (direct), or through this daemon's media
            // bridge (proxied, `DaemonService.OpenMediaBridge`). The daemon
            // mints a ticket here only when asked to.
            let opened = if r.mint {
                self.spaces()
                    .open_stream_entry(&r.window_id, options)
                    .await
                    .map_err(|e| st(e.into()))?
            } else {
                decided
            };
            let route = serde_json::to_value(opened.route)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default();
            let access = match &opened.access {
                cua_spaces::stream_registry::Access::Owner => "owner",
                cua_spaces::stream_registry::Access::Grant(_) => "grant",
                cua_spaces::stream_registry::Access::None => "none",
            };
            ok(pb::OpenStreamEntryResponse {
                route,
                access: access.into(),
                minted_by: opened.minted_by,
                ticket_json: match &opened.ticket {
                    Some(t) => serde_json::to_string(t)
                        .map_err(|e| tonic::Status::internal(e.to_string()))?,
                    None => String::new(),
                },
                origin_space: opened.entry.origin_space,
                origin_window_id: opened.entry.window_id,
            })
        }

        async fn list_orphans(
            &self,
            _: tonic::Request<pb::ListOrphansRequest>,
        ) -> R<pb::ListOrphansResponse> {
            ok(pb::ListOrphansResponse {
                orphans: crate::children::orphans(&self.0),
            })
        }

        async fn set_space_children(
            &self,
            req: tonic::Request<pb::SetSpaceChildrenRequest>,
        ) -> R<pb::SetSpaceChildrenResponse> {
            let r = req.into_inner();
            let id = self
                .spaces()
                .resolve(&r.space)
                .map_err(|e| st(e.into()))?
                .to_string();
            let mut space = record(self.spaces(), &id).await.map_err(st)?;
            if r.enabled {
                turn_on_children(self.spaces(), &mut space)?;
            } else {
                self.spaces()
                    .set_children(&id, false)
                    .map_err(|e| st(e.into()))?;
                if let Some(a) = self.0.spawn_authority() {
                    a.revoke(&id);
                }
                space.children = false;
            }
            ok(pb::SetSpaceChildrenResponse { space: Some(space) })
        }

        async fn rename_space(
            &self,
            req: tonic::Request<pb::RenameSpaceRequest>,
        ) -> R<pb::RenameSpaceResponse> {
            let r = req.into_inner();
            let info = self
                .spaces()
                .rename(&r.space, &r.name)
                .await
                .map_err(|e| st(e.into()))?;
            let space = record(self.spaces(), &info.id).await.map_err(st)?;
            ok(pb::RenameSpaceResponse { space: Some(space) })
        }

        async fn delete_space(
            &self,
            req: tonic::Request<pb::DeleteSpaceRequest>,
        ) -> R<pb::DeleteSpaceResponse> {
            let req = req.into_inner();
            let space = req.space;
            let id = self.id_of(&space);
            // Its child Spaces go first, unless it keeps them.
            let gone = if req.keep_children {
                vec![]
            } else {
                self.spaces().descendants(&space).unwrap_or_default()
            };
            let message = self
                .spaces()
                .delete_tree(&space, req.keep_children)
                .await
                .map_err(|e| st(e.into()))?;
            for id in gone.iter().chain([&id]) {
                self.ended(id).await;
            }
            ok(pb::DeleteSpaceResponse { message })
        }

        async fn delete_spaces(
            &self,
            req: tonic::Request<pb::DeleteSpacesRequest>,
        ) -> R<pb::DeleteSpacesResponse> {
            let spaces = req.into_inner().spaces;
            let ids: Vec<_> = spaces.iter().map(|s| self.id_of(s)).collect();
            let results = self.spaces().delete_many(&spaces).await;
            for (r, id) in results.iter().zip(ids) {
                if r.ok {
                    self.ended(&id).await;
                }
            }
            ok(pb::DeleteSpacesResponse {
                results: results.iter().map(Into::into).collect(),
            })
        }

        async fn leave_spaces(
            &self,
            req: tonic::Request<pb::LeaveSpacesRequest>,
        ) -> R<pb::LeaveSpacesResponse> {
            let spaces = req.into_inner().spaces;
            let results = self.spaces().leave_many(&spaces).await;
            for r in results.iter().filter(|r| r.ok) {
                self.rt().detach(&r.id).await;
            }
            ok(pb::LeaveSpacesResponse {
                results: results.iter().map(Into::into).collect(),
            })
        }

        async fn connect_space(
            &self,
            req: tonic::Request<pb::ConnectSpaceRequest>,
        ) -> R<pb::ConnectSpaceResponse> {
            let started = std::time::Instant::now();
            let space = self
                .spaces()
                .space(&req.into_inner().space)
                .await
                .map_err(|e| st(e.into()))?;
            // `stream.open` timing (debug): resolving the Space, which is the
            // first hop of every stream a viewer opens.
            tracing::debug!(
                target: "cua::stream::timing",
                hop = "connect_space",
                ms = started.elapsed().as_secs_f64() * 1e3,
                "stream.open"
            );
            let id = space.id().to_string();
            let base = self.0.info.lock().unwrap().loopback_url.clone();
            if base.is_empty() {
                return Err(st(Error::Unsupported(
                    "the Space env passthrough needs the daemon's loopback listener".into(),
                )));
            }
            let key = passthrough::space_key(&id);
            let services = space
                .declared_services()
                .iter()
                .map(|(name, svc)| {
                    let mount =
                        format!("/v1/spaces/{key}/svc/{}", passthrough::encode_segment(name));
                    pb::SpaceServiceEndpoint {
                        name: name.clone(),
                        url: format!("{base}{mount}"),
                        mcp_path: svc.mcp_path.clone(),
                        token: self.rt().grant_service(&mount, &id),
                    }
                })
                .collect();
            let (env_url, token) = if space.has_spacesd() {
                let mount = format!("/v1/spaces/{key}/env");
                let token = self.rt().grant_service(&mount, &id);
                (format!("{base}{mount}"), token)
            } else {
                Default::default()
            };
            ok(pb::ConnectSpaceResponse {
                space: Some(record(self.spaces(), &id).await.map_err(st)?),
                env_url,
                token,
                capabilities: space.capabilities().encode_to_vec(),
                services,
                route: space
                    .route()
                    .map(cua_spaces::ChannelRoute::describe)
                    .unwrap_or_default(),
                bulk: space
                    .bulk_path()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default(),
                transport: transport_of(&space),
                fallback_reason: space.fallback_reason().unwrap_or_default().to_owned(),
            })
        }

        async fn get_space_route(
            &self,
            req: tonic::Request<pb::GetSpaceRouteRequest>,
        ) -> R<pb::GetSpaceRouteResponse> {
            let space = self
                .spaces()
                .space(&req.into_inner().space)
                .await
                .map_err(|e| st(e.into()))?;
            let route = space.route();
            ok(pb::GetSpaceRouteResponse {
                route: route
                    .map(cua_spaces::ChannelRoute::describe)
                    .unwrap_or_default(),
                direct: route.is_some_and(cua_spaces::ChannelRoute::is_direct),
                transport: transport_of(&space),
                fallback_reason: space.fallback_reason().unwrap_or_default().to_owned(),
            })
        }

        async fn list_space_tools(
            &self,
            _: tonic::Request<pb::ListSpaceToolsRequest>,
        ) -> R<pb::ListSpaceToolsResponse> {
            let server = self.mcp();
            ok(pb::ListSpaceToolsResponse {
                tools_json: server.tools_list().to_string(),
            })
        }

        async fn call_space_tool(
            &self,
            req: tonic::Request<pb::CallSpaceToolRequest>,
        ) -> R<pb::CallSpaceToolResponse> {
            // Who is calling: this machine's user, or the relay account a
            // host's cua-spacesd verified and forwarded (the same metadata
            // the host services read). Tools that record an author (the
            // Space thread) stamp it from here, never from the arguments.
            let caller = cua_spaces::host_spaces::HostCaller::from_grpc_metadata(req.metadata())
                .map_err(|e| st(e.into()))?;
            let caller = cua_spaces::extension::Caller::from_host(&caller);
            let r = req.into_inner();
            let app_method = cua_spaces::agents::keys::is_app_method(&r.name);
            let reach = cua_spaces::reach::is_app_method(&r.name);
            if !app_method && !reach && cua_spaces::contract::tool(&r.name).is_none() {
                return Err(st(Error::NotFound(format!("Spaces tool {}", r.name))));
            }
            let args: serde_json::Value = if r.arguments_json.trim().is_empty() {
                serde_json::json!({})
            } else {
                // Never quote the arguments: agent_keys.set carries a key.
                serde_json::from_str(&r.arguments_json)
                    .map_err(|_| st(Error::InvalidArgument("arguments_json is not JSON".into())))?
            };
            // The app's Settings → Connections methods: not contract tools, so no
            // MCP server lists or forwards them to an agent.
            let out = if reach {
                // Whether a Space can take work now: the app asks before it hands a job over.
                cua_spaces::reach::app_call(self.spaces(), &r.name, args)
                    .await
                    .unwrap_or_else(|| {
                        cua_spaces::mcp::ToolOutcome::error_message("not_found", r.name.clone())
                    })
            } else if app_method {
                cua_spaces::agents::keys::app_tool_async(&r.name, args)
                    .await
                    .unwrap_or_else(|| {
                        cua_spaces::mcp::ToolOutcome::error_message("not_found", r.name.clone())
                    })
            } else {
                caller.scope(self.mcp().call(&r.name, args)).await
            };
            ok(pb::CallSpaceToolResponse {
                content_json: serde_json::Value::Array(out.content).to_string(),
                structured_json: out.structured.map(|s| s.to_string()).unwrap_or_default(),
                is_error: out.is_error,
                meta_json: out.meta.map(|m| m.to_string()).unwrap_or_default(),
            })
        }

        async fn list_hosts(
            &self,
            _: tonic::Request<pb::ListHostsRequest>,
        ) -> R<pb::ListHostsResponse> {
            let hosts = self
                .spaces()
                .hosts()
                .await
                .map_err(|e| st(e.into()))?
                .into_iter()
                .map(|h| pb::SpacesHost {
                    id: h.id,
                    name: h.name,
                    via: h.via,
                    online: h.online,
                    os: h.os,
                    limits: h
                        .limits
                        .into_iter()
                        .map(|l| pb::SpacesHostLimit {
                            resource: l.resource,
                            used: l.used,
                            limit: l.limit,
                            reason: l.reason,
                        })
                        .collect(),
                    load: h.node.map(|n| pb::SpacesHostLoad {
                        millicpus_total: n.millicpus_total,
                        millicpus_free: n.millicpus_free,
                        memory_total_mb: n.memory_total_mb,
                        memory_free_mb: n.memory_free_mb,
                        spaces: n.running.values().sum(),
                        problem: n.problem,
                        kinds: n.kinds,
                    }),
                })
                .collect();
            ok(pb::ListHostsResponse { hosts })
        }

        async fn pool_request(
            &self,
            r: tonic::Request<pb::PoolRequestRequest>,
        ) -> R<pb::PoolRequestResponse> {
            let r = r.into_inner();
            let target = if r.target.is_empty() {
                "local"
            } else {
                r.target.as_str()
            };
            if !matches!(target, "local" | "pool") {
                return Err(st(Error::InvalidArgument(format!(
                    "target {target:?}: use local or pool"
                ))));
            }
            let params: serde_json::Value = if r.params_json.trim().is_empty() {
                serde_json::Value::Null
            } else {
                serde_json::from_str(&r.params_json)
                    .map_err(|e| st(Error::InvalidArgument(format!("params_json: {e}"))))?
            };
            for a in self.rt().attached_extensions() {
                if let Some(fut) = a.pool_request(target, &r.method, params.clone()) {
                    let (status, body) = fut.await;
                    return ok(pb::PoolRequestResponse {
                        status: u32::from(status),
                        body_json: body.to_string(),
                    });
                }
            }
            Err(st(Error::Unsupported(
                "batch runs on your machines ship with Cua Spaces (this daemon has none)".into(),
            )))
        }

        async fn get_space_thumbnail(
            &self,
            req: tonic::Request<pb::GetSpaceThumbnailRequest>,
        ) -> R<pb::GetSpaceThumbnailResponse> {
            let r = req.into_inner();
            let t = self
                .spaces()
                .thumbnail(&r.space, r.max_age.as_ref().map(from_dur))
                .await
                .map_err(|e| st(e.into()))?;
            ok(pb::GetSpaceThumbnailResponse {
                image: t.image,
                format: t.format,
                width: t.width,
                height: t.height,
                captured_at: Some(crate::convert::ts(t.captured_at)),
            })
        }

        async fn get_resources(
            &self,
            req: tonic::Request<pb::GetResourcesRequest>,
        ) -> R<pb::GetResourcesResponse> {
            let snapshot = self
                .spaces()
                .resources(req.into_inner().visible)
                .await
                .map_err(|e| st(e.into()))?;
            ok(pb::GetResourcesResponse {
                snapshot: Some((&snapshot).into()),
            })
        }

        type WatchResourcesStream = std::pin::Pin<
            Box<
                dyn tokio_stream::Stream<
                        Item = std::result::Result<pb::WatchResourcesResponse, tonic::Status>,
                    > + Send,
            >,
        >;

        async fn watch_resources(
            &self,
            req: tonic::Request<pb::WatchResourcesRequest>,
        ) -> R<Self::WatchResourcesStream> {
            let mut watch = self.spaces().watch_resources(req.into_inner().visible);
            let (tx, rx) = tokio::sync::mpsc::channel(8);
            // The watch is the interest: it ends with the stream, so the
            // sampler stops when the last reader is gone.
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        event = watch.next() => {
                            let Some(event) = event else { break };
                            if tx.send(Ok((&event).into())).await.is_err() {
                                break;
                            }
                        }
                        _ = tx.closed() => break,
                    }
                }
            });
            ok(Box::pin(tokio_stream::wrappers::ReceiverStream::new(rx)))
        }

        type WatchSpacesStream = std::pin::Pin<
            Box<
                dyn tokio_stream::Stream<
                        Item = std::result::Result<pb::WatchSpacesResponse, tonic::Status>,
                    > + Send,
            >,
        >;

        async fn watch_spaces(
            &self,
            _: tonic::Request<pb::WatchSpacesRequest>,
        ) -> R<Self::WatchSpacesStream> {
            let mut watch = self.spaces().watch_list();
            let (tx, rx) = tokio::sync::mpsc::channel(4);
            // The subscription is the interest: it ends with the stream, so
            // the watcher stops when the last reader is gone.
            tokio::spawn(async move {
                let mut generation = watch.generation();
                loop {
                    if tx
                        .send(Ok(pb::WatchSpacesResponse { generation }))
                        .await
                        .is_err()
                    {
                        break;
                    }
                    tokio::select! {
                        g = watch.changed() => match g {
                            Some(g) => generation = g,
                            None => break,
                        },
                        _ = tx.closed() => break,
                    }
                }
            });
            ok(Box::pin(tokio_stream::wrappers::ReceiverStream::new(rx)))
        }
    }
}

#[cfg(not(feature = "spaces"))]
mod imp {
    use super::*;

    fn off<T>() -> R<T> {
        Err(st(Error::Unsupported(
            "this daemon was built without Spaces (feature `spaces`)".into(),
        )))
    }

    #[tonic::async_trait]
    impl SpaceService for Svc {
        async fn add_space(
            &self,
            _: tonic::Request<pb::AddSpaceRequest>,
        ) -> R<pb::AddSpaceResponse> {
            off()
        }
        async fn list_spaces(
            &self,
            _: tonic::Request<pb::ListSpacesRequest>,
        ) -> R<pb::ListSpacesResponse> {
            off()
        }
        async fn remove_space(
            &self,
            _: tonic::Request<pb::RemoveSpaceRequest>,
        ) -> R<pb::RemoveSpaceResponse> {
            off()
        }
        async fn list_volumes(
            &self,
            _: tonic::Request<pb::ListVolumesRequest>,
        ) -> R<pb::ListVolumesResponse> {
            off()
        }
        async fn create_volume(
            &self,
            _: tonic::Request<pb::CreateVolumeRequest>,
        ) -> R<pb::CreateVolumeResponse> {
            off()
        }
        async fn delete_volume(
            &self,
            _: tonic::Request<pb::DeleteVolumeRequest>,
        ) -> R<pb::DeleteVolumeResponse> {
            off()
        }
        async fn resolve_space(
            &self,
            _: tonic::Request<pb::ResolveSpaceRequest>,
        ) -> R<pb::ResolveSpaceResponse> {
            off()
        }
        async fn provision_local_space(
            &self,
            _: tonic::Request<pb::ProvisionLocalSpaceRequest>,
        ) -> R<pb::ProvisionLocalSpaceResponse> {
            off()
        }
        async fn release_space(
            &self,
            _: tonic::Request<pb::ReleaseSpaceRequest>,
        ) -> R<pb::ReleaseSpaceResponse> {
            off()
        }

        async fn create_space(
            &self,
            _: tonic::Request<pb::CreateSpaceRequest>,
        ) -> R<pb::CreateSpaceResponse> {
            off()
        }

        type CreateSpaceStreamStream = std::pin::Pin<
            Box<
                dyn tokio_stream::Stream<
                        Item = std::result::Result<pb::CreateSpaceStreamResponse, tonic::Status>,
                    > + Send,
            >,
        >;

        async fn create_space_stream(
            &self,
            _: tonic::Request<pb::CreateSpaceStreamRequest>,
        ) -> R<Self::CreateSpaceStreamStream> {
            off()
        }

        type BuildSpaceStream = std::pin::Pin<
            Box<
                dyn tokio_stream::Stream<
                        Item = std::result::Result<pb::BuildSpaceResponse, tonic::Status>,
                    > + Send,
            >,
        >;

        async fn build_space(
            &self,
            _: tonic::Request<pb::BuildSpaceRequest>,
        ) -> R<Self::BuildSpaceStream> {
            off()
        }

        async fn list_builds(
            &self,
            _: tonic::Request<pb::ListBuildsRequest>,
        ) -> R<pb::ListBuildsResponse> {
            off()
        }

        async fn delete_build(
            &self,
            _: tonic::Request<pb::DeleteBuildRequest>,
        ) -> R<pb::DeleteBuildResponse> {
            off()
        }

        async fn set_space_lifetime(
            &self,
            _: tonic::Request<pb::SetSpaceLifetimeRequest>,
        ) -> R<pb::SetSpaceLifetimeResponse> {
            off()
        }

        async fn set_space_egress(
            &self,
            _: tonic::Request<pb::SetSpaceEgressRequest>,
        ) -> R<pb::SetSpaceEgressResponse> {
            off()
        }
        async fn set_space_children(
            &self,
            _: tonic::Request<pb::SetSpaceChildrenRequest>,
        ) -> R<pb::SetSpaceChildrenResponse> {
            off()
        }
        async fn get_tree_budget(
            &self,
            _: tonic::Request<pb::GetTreeBudgetRequest>,
        ) -> R<pb::GetTreeBudgetResponse> {
            off()
        }
        async fn set_tree_budget(
            &self,
            _: tonic::Request<pb::SetTreeBudgetRequest>,
        ) -> R<pb::SetTreeBudgetResponse> {
            off()
        }

        async fn get_space_network(
            &self,
            _: tonic::Request<pb::GetSpaceNetworkRequest>,
        ) -> R<pb::GetSpaceNetworkResponse> {
            off()
        }

        async fn set_space_network(
            &self,
            _: tonic::Request<pb::SetSpaceNetworkRequest>,
        ) -> R<pb::SetSpaceNetworkResponse> {
            off()
        }

        async fn get_space_network_log(
            &self,
            _: tonic::Request<pb::GetSpaceNetworkLogRequest>,
        ) -> R<pb::GetSpaceNetworkLogResponse> {
            off()
        }
        async fn list_stream_windows(
            &self,
            _: tonic::Request<pb::ListStreamWindowsRequest>,
        ) -> R<pb::ListStreamWindowsResponse> {
            off()
        }
        async fn open_stream_entry(
            &self,
            _: tonic::Request<pb::OpenStreamEntryRequest>,
        ) -> R<pb::OpenStreamEntryResponse> {
            off()
        }
        async fn list_orphans(
            &self,
            _: tonic::Request<pb::ListOrphansRequest>,
        ) -> R<pb::ListOrphansResponse> {
            off()
        }

        async fn delete_space(
            &self,
            _: tonic::Request<pb::DeleteSpaceRequest>,
        ) -> R<pb::DeleteSpaceResponse> {
            off()
        }
        async fn delete_spaces(
            &self,
            _: tonic::Request<pb::DeleteSpacesRequest>,
        ) -> R<pb::DeleteSpacesResponse> {
            off()
        }
        async fn leave_spaces(
            &self,
            _: tonic::Request<pb::LeaveSpacesRequest>,
        ) -> R<pb::LeaveSpacesResponse> {
            off()
        }
        async fn set_space_clipboard(
            &self,
            _: tonic::Request<pb::SetSpaceClipboardRequest>,
        ) -> R<pb::SetSpaceClipboardResponse> {
            off()
        }
        async fn set_space_volume(
            &self,
            _: tonic::Request<pb::SetSpaceVolumeRequest>,
        ) -> R<pb::SetSpaceVolumeResponse> {
            off()
        }
        async fn rename_space(
            &self,
            _: tonic::Request<pb::RenameSpaceRequest>,
        ) -> R<pb::RenameSpaceResponse> {
            off()
        }
        async fn connect_space(
            &self,
            _: tonic::Request<pb::ConnectSpaceRequest>,
        ) -> R<pb::ConnectSpaceResponse> {
            off()
        }
        async fn list_space_tools(
            &self,
            _: tonic::Request<pb::ListSpaceToolsRequest>,
        ) -> R<pb::ListSpaceToolsResponse> {
            off()
        }
        async fn call_space_tool(
            &self,
            _: tonic::Request<pb::CallSpaceToolRequest>,
        ) -> R<pb::CallSpaceToolResponse> {
            off()
        }
        async fn list_hosts(
            &self,
            _: tonic::Request<pb::ListHostsRequest>,
        ) -> R<pb::ListHostsResponse> {
            off()
        }
        async fn pool_request(
            &self,
            _: tonic::Request<pb::PoolRequestRequest>,
        ) -> R<pb::PoolRequestResponse> {
            off()
        }
        async fn get_space_thumbnail(
            &self,
            _: tonic::Request<pb::GetSpaceThumbnailRequest>,
        ) -> R<pb::GetSpaceThumbnailResponse> {
            off()
        }
        async fn get_space_route(
            &self,
            _: tonic::Request<pb::GetSpaceRouteRequest>,
        ) -> R<pb::GetSpaceRouteResponse> {
            off()
        }

        async fn get_resources(
            &self,
            _: tonic::Request<pb::GetResourcesRequest>,
        ) -> R<pb::GetResourcesResponse> {
            off()
        }

        type WatchResourcesStream = std::pin::Pin<
            Box<
                dyn tokio_stream::Stream<
                        Item = std::result::Result<pb::WatchResourcesResponse, tonic::Status>,
                    > + Send,
            >,
        >;

        async fn watch_resources(
            &self,
            _: tonic::Request<pb::WatchResourcesRequest>,
        ) -> R<Self::WatchResourcesStream> {
            off()
        }

        type WatchSpacesStream = std::pin::Pin<
            Box<
                dyn tokio_stream::Stream<
                        Item = std::result::Result<pb::WatchSpacesResponse, tonic::Status>,
                    > + Send,
            >,
        >;

        async fn watch_spaces(
            &self,
            _: tonic::Request<pb::WatchSpacesRequest>,
        ) -> R<Self::WatchSpacesStream> {
            off()
        }
    }
}
