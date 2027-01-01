//! Where a Space or job goes: in-memory scoring over what each host last
//! reported ([`cua_proto::env::v1::HostNodeStatus`]), Modal-style. The
//! scheduler ranks the hosts that fit, asks the best one directly, and the
//! host accepts or rejects from its own free resources; a rejection moves
//! on to the next. Nothing here touches a database.

use cua_proto::env::v1 as pb;

/// How to choose among hosts that fit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Policy {
    /// The least loaded host first: spreads work (and the blast radius of
    /// a host failure). The default.
    #[default]
    Spread,
    /// The most loaded host that still fits first: packs work, so other
    /// hosts stay idle (and can sleep or be removed).
    Pack,
    /// A durable drive: the most reliable machine first (always on, then a
    /// laptop on power, then one on battery; never the laptop the user is
    /// closing), spread by free capacity among equals. Capacity still gates:
    /// a machine that does not fit is not chosen.
    Durable,
}

impl Policy {
    /// `spread` or `pack`.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "spread" => Some(Self::Spread),
            "pack" | "binpack" => Some(Self::Pack),
            "durable" => Some(Self::Durable),
            _ => None,
        }
    }
}

/// What the work needs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Need {
    /// The image is on a registry only this network reaches
    /// ([`image_is_private`]): elastic capacity cannot pull it.
    pub private_image: bool,
    /// `container`, `vm`, `microvm`, or empty (any).
    pub kind: String,
    /// A runtime word, or empty (any).
    pub runtime: String,
    /// The host OS it needs (`macos` for a macOS guest, or what the
    /// submitter asked for), or empty.
    pub host_os: String,
    /// The host CPU architecture it needs, or empty.
    pub arch: String,
    /// The one host it must go to (by name), `cloud:<provider>` for any host
    /// of that cloud ([`cloud_pin`]), or empty.
    pub on: String,
    /// Its warm-pool shape ([`warm_key`]); empty: never warm.
    pub shape: String,
    /// CPU (thousandths).
    pub millicpus: u32,
    /// Memory (MiB).
    pub memory_mb: u64,
    /// The accelerator it needs: `gpu` (any), `apple`, `nvidia`, or empty
    /// (none), matched against `HostNodeStatus.accelerators`
    /// ([`crate::model::accelerator_fits`]).
    pub accelerator: String,
    /// It asks for host services (`HostJobSpec.services`): only a host that
    /// reports `HostNodeStatus.job_services` may run it, because an older
    /// host would drop the field and run the job without them.
    pub services: bool,
    /// It was submitted from inside a Space ([`crate::model::from_space`]):
    /// no elastic capacity and no machine a cloud supplied may run it.
    pub no_cloud: bool,
}

/// The provider of a `cloud:<provider>` placement (`cloud:aws`: any host
/// that cloud supplied to the pool), if `on` is one.
pub fn cloud_pin(on: &str) -> Option<&str> {
    on.strip_prefix("cloud:").filter(|p| !p.is_empty())
}

/// One host as the scheduler sees it now.
#[derive(Clone, Debug, Default)]
pub struct Candidate {
    /// Its name.
    pub name: String,
    /// Healthy and not draining.
    pub ready: bool,
    /// Its OS (`linux`, `macos`, `windows`).
    pub os: String,
    /// What it last reported (`None`: a host that does not report).
    pub status: Option<pb::HostNodeStatus>,
    /// CPU the scheduler already sent it since that report (thousandths).
    pub pending_millicpus: u64,
    /// Memory sent since the report (MiB).
    pub pending_memory_mb: u64,
    /// Jobs sent since the report.
    pub pending_jobs: u32,
    /// Video memory sent since the report (MiB).
    pub pending_vram_mb: u64,
    /// Elastic capacity (a cloud provider that bills by the second): used
    /// only when no host fits, or when asked for by name.
    pub elastic: bool,
    /// Takes only work that names it (`on`): a machine that does not
    /// provide Spaces still runs its own user's local runs.
    pub pinned: bool,
    /// Pinned, and so is every other machine here that is no cloud's: work
    /// that may use no cloud (`Need::no_cloud`) goes here without naming it,
    /// having nowhere else to go.
    pub last_own: bool,
    /// The cloud that supplied this host (`aws`), or empty: what a
    /// `cloud:<provider>` job (`Need::on`) matches.
    pub provider: String,
    /// The share (0..1) of its CPUs other work keeps busy right now (the
    /// load average). Only lowers its score, among hosts that fit; it never
    /// makes work misfit.
    pub busy: f64,
    /// What the machine says about its own reliability ([`crate::reliability`]),
    /// when it does; [`Policy::Durable`] scores a machine that does not say as
    /// [`crate::reliability::UNKNOWN`].
    pub reliability: Option<crate::reliability::Facts>,
}

/// How far elastic (not yet running) capacity scores below every host that
/// fits now.
pub const ELASTIC_PENALTY: f64 = 3.0;
/// How much a fully busy host's score drops (a tie-break: a host with
/// more room left still wins unless the difference is small).
const BUSY_WEIGHT: f64 = 0.1;

impl Candidate {
    /// Whether a cloud supplies it: elastic capacity, or a machine added there.
    pub fn is_cloud(&self) -> bool {
        self.elastic || !self.provider.is_empty()
    }

    /// CPU free after what is pending.
    pub fn free_millicpus(&self) -> i64 {
        self.status
            .as_ref()
            .map_or(i64::MAX, |s| i64::from(s.millicpus_free))
            - self.pending_millicpus as i64
    }

    /// Memory free after what is pending.
    pub fn free_memory_mb(&self) -> i64 {
        self.status
            .as_ref()
            .map_or(i64::MAX, |s| s.memory_free_mb as i64)
            - self.pending_memory_mb as i64
    }

    /// The host's measured VM capacity, when `need` is a `vm` Space and the
    /// host measures it (`HostMeasured.vm_memory_known`).
    fn vm_measured(&self, need: &Need) -> Option<&pb::HostMeasured> {
        (need.kind == "vm")
            .then_some(self.measured())
            .flatten()
            .filter(|m| m.vm_memory_known)
    }

    /// What the host measured, when it reports it.
    fn measured(&self) -> Option<&pb::HostMeasured> {
        self.status.as_ref()?.measured.as_ref()
    }

    /// The CPU `need` takes here (thousandths): a `vm` Space's vCPUs share
    /// host CPUs by the host's VM overcommit.
    pub fn cpu_need(&self, need: &Need) -> u32 {
        match self.measured() {
            Some(m) if need.kind == "vm" && m.vcpu_overcommit > 1.0 => {
                (f64::from(need.millicpus) / f64::from(m.vcpu_overcommit)).ceil() as u32
            }
            _ => need.millicpus,
        }
    }

    /// The memory `need` takes here (MiB): for a `vm` Space on a host that
    /// measures its VMs, what a running VM there uses (copy-on-write
    /// snapshot memory shared), at most its guest RAM; else its guest RAM.
    pub fn memory_need(&self, need: &Need) -> u64 {
        match self.vm_measured(need) {
            Some(s) => crate::node::expected_vm_mb(need.memory_mb, s.vm_typical_mb),
            None => need.memory_mb,
        }
    }

    /// Memory free for `need` after what is pending: measured VM memory for
    /// a `vm` Space on a host that measures it, else unreserved memory.
    pub fn free_memory_for(&self, need: &Need) -> i64 {
        match self.vm_measured(need) {
            Some(s) => s.vm_memory_free_mb as i64 - self.pending_memory_mb as i64,
            None => self.free_memory_mb(),
        }
    }

    /// Why `need` does not fit here, if it does not.
    pub fn misfit(&self, need: &Need) -> Option<String> {
        self.misfit_with(need, true)
    }

    /// Whether `need` matches this host (kind, runtime, OS, name) but the
    /// host has no room for it now: a shortage of CPU, memory or job
    /// slots, as opposed to a host that can never take it.
    pub fn lacks_room(&self, need: &Need) -> bool {
        self.misfit_with(need, true).is_some() && self.misfit_with(need, false).is_none()
    }

    fn misfit_with(&self, need: &Need, check_room: bool) -> Option<String> {
        if need.no_cloud && self.is_cloud() {
            return Some(crate::model::cloud_refused(&self.name));
        }
        if let Some(p) = cloud_pin(&need.on) {
            if self.provider != p {
                return Some(format!("{} is not a {p} host", self.name));
            }
        } else if !need.on.is_empty() && need.on != self.name {
            return Some(format!("{} is not {}", self.name, need.on));
        }
        if self.pinned
            && need.on != self.name
            && cloud_pin(&need.on).is_none()
            && !(need.no_cloud && self.last_own)
        {
            return Some(format!(
                "{} takes only work that names it (it does not provide Spaces)",
                self.name
            ));
        }
        if !self.ready {
            return Some(format!("{} is not ready", self.name));
        }
        if !need.host_os.is_empty() && !self.os.is_empty() && self.os != need.host_os {
            return Some(format!(
                "{} runs {}, not {}",
                self.name, self.os, need.host_os
            ));
        }
        if !need.arch.is_empty()
            && let Some(s) = &self.status
            && !s.arch.is_empty()
            && crate::model::normalize_arch(&s.arch) != crate::model::normalize_arch(&need.arch)
        {
            return Some(format!("{} is {}, not {}", self.name, s.arch, need.arch));
        }
        let Some(s) = &self.status else {
            // A host that does not report capacity: only plain requests.
            return (!need.kind.is_empty() && need.kind != "container" && need.kind != "vm")
                .then(|| format!("{} does not report what it creates", self.name));
        };
        if !s.problem.is_empty() {
            return Some(format!("{}: {}", self.name, s.problem));
        }
        if s.draining {
            return Some(format!("{} is draining", self.name));
        }
        if self.elastic && need.private_image {
            return Some(format!(
                "{} cannot pull an image from a registry on your own network",
                self.name
            ));
        }
        if need.kind == crate::model::KIND_PROCESS {
            return Some(crate::model::process_refused());
        }
        if need.kind == crate::model::KIND_MACHINE && !s.kinds.contains(&need.kind) {
            return Some(format!(
                "{} is not dedicated (only a machine created for this work, such as a `cua cloud add \
                 aws` host, offers its own Space)",
                self.name
            ));
        }
        if !need.kind.is_empty() && !s.kinds.contains(&need.kind) {
            if need.kind == "microvm" {
                return Some(format!(
                    "{} does not create microvm Spaces (they need KVM on Linux or Apple Containerization on macOS 26; a gVisor container works there)",
                    self.name
                ));
            }
            return Some(format!(
                "{} does not create {} Spaces",
                self.name, need.kind
            ));
        }
        if need.services && !s.job_services {
            return Some(format!(
                "{} does not support job services (it predates HostJobSpec.services and would \
                 run the job without them); upgrade cua on that host",
                self.name
            ));
        }
        let after_pending = crate::model::reserve_vram(&s.accelerators, self.pending_vram_mb);
        if !crate::model::accelerator_fits(&need.accelerator, &after_pending) {
            return Some(if s.accelerators.is_empty() {
                format!("{} has no {} accelerator", self.name, need.accelerator)
            } else {
                format!(
                    "{} has {}, not a {} accelerator",
                    self.name,
                    s.accelerators.join(", "),
                    need.accelerator
                )
            });
        }
        if !need.runtime.is_empty() && !s.runtimes.contains(&need.runtime) {
            return Some(format!("{} does not offer {}", self.name, need.runtime));
        }
        if !check_room {
            return None;
        }
        if s.jobs_max > 0 && s.jobs_running + self.pending_jobs >= s.jobs_max {
            return Some(format!("{} runs its most jobs", self.name));
        }
        if let Some(m) = self.measured()
            && m.memory_pressure >= 2
        {
            if s.memory_total_mb > 0 {
                return Some(format!(
                    "{}'s memory pressure is critical ({} of {} MiB available)",
                    self.name, m.memory_available_mb, s.memory_total_mb
                ));
            }
            return Some(format!("{}'s memory pressure is critical", self.name));
        }
        if self.free_millicpus() < i64::from(self.cpu_need(need)) {
            return Some(format!("{} has not enough CPU free", self.name));
        }
        if self.free_memory_for(need) < self.memory_need(need) as i64 {
            return Some(match self.vm_measured(need) {
                Some(_) => format!(
                    "{} has not enough VM memory free ({} MiB; a VM there uses about {} MiB)",
                    self.name,
                    self.free_memory_for(need).max(0),
                    self.memory_need(need)
                ),
                None => format!("{} has not enough memory free", self.name),
            });
        }
        None
    }

    /// How reliable this machine says it is (or [`crate::reliability::UNKNOWN`]).
    pub fn reliability_score(&self) -> f64 {
        self.reliability
            .as_ref()
            .map_or(crate::reliability::UNKNOWN, crate::reliability::score) as f64
    }

    /// Whether a ready warm-pool member of `need`'s shape waits here.
    pub fn warm_for(&self, need: &Need) -> bool {
        !need.shape.is_empty()
            && self
                .status
                .as_ref()
                .and_then(|s| s.warm.get(&need.shape))
                .is_some_and(|n| *n > 0)
    }

    /// The share of the host left free after placing `need` (0..1).
    fn free_after(&self, need: &Need) -> f64 {
        let Some(s) = &self.status else {
            return 0.0;
        };
        let cpu = if s.millicpus_total == 0 {
            0.0
        } else {
            (self.free_millicpus() - i64::from(self.cpu_need(need))) as f64
                / f64::from(s.millicpus_total)
        };
        let mem = if s.memory_total_mb == 0 {
            0.0
        } else {
            (self.free_memory_for(need) - self.memory_need(need) as i64) as f64
                / s.memory_total_mb as f64
        };
        cpu.min(mem).clamp(0.0, 1.0)
    }

    /// Higher is better; `None` when `need` does not fit.
    pub fn score(&self, need: &Need, policy: Policy) -> Option<f64> {
        if self.misfit(need).is_some() {
            return None;
        }
        // A host that does not report goes after every host that does.
        if self.status.is_none() {
            return Some(-1.0);
        }
        Some(self.policy_score(self.free_after(need), need, policy))
    }

    /// The score of a host that fits, given the share of it left free after
    /// the placement (`free_after`, 0..1): the policy's term plus the terms
    /// every placement shares (memory pressure, a warm member, elastic
    /// capacity last). The one scoring model: [`Candidate::score`] and
    /// batch placement ([`crate::batch`]) both use it.
    pub fn policy_score(&self, free_after: f64, need: &Need, policy: Policy) -> f64 {
        let mut s = match policy {
            Policy::Spread => free_after,
            Policy::Pack => 1.0 - free_after,
            // Reliability in whole classes (1000 apart) dominates; free
            // capacity (0..1) only orders machines of one class.
            Policy::Durable => {
                self.reliability_score() / crate::reliability::STEP as f64 + free_after
            }
        };
        // A host already compressing or swapping goes after the others.
        if self.measured().is_some_and(|m| m.memory_pressure == 1) {
            s -= 1.0;
        }
        // A ready warm-pool member of this shape: no cold start there.
        if self.warm_for(need) {
            s += 2.0;
        }
        // Other work keeps its CPUs busy: a soft tie-break among hosts that
        // fit, never a refusal.
        s -= BUSY_WEIGHT * self.busy.clamp(0.0, 1.0);
        // Elastic capacity goes after every host that fits.
        if self.elastic { s - ELASTIC_PENALTY } else { s }
    }
}

/// The warm-pool shape of a Space:
/// `<image>|<kind>|<runtime>|<cpus>|<memory_mb>`, as hosts report ready
/// members (`HostNodeStatus.warm`). An empty part is auto (kind, runtime)
/// or the default size (`cpus` and `memory_mb` 0).
pub fn warm_key(image: &str, kind: &str, runtime: &str, cpus: u32, memory_mb: u64) -> String {
    let w = |s: &str| crate::model::normalize_auto(s);
    let n = |v: u64| if v == 0 { String::new() } else { v.to_string() };
    format!(
        "{}|{}|{}|{}|{}",
        image.trim(),
        w(kind),
        w(runtime),
        n(u64::from(cpus)),
        n(memory_mb)
    )
}

/// Whether `image` names a registry only machines on your own network
/// reach: an IP address, `localhost`, or a host name without a dot.
pub fn image_is_private(image: &str) -> bool {
    let Some((first, _)) = image.split_once('/') else {
        return false; // Docker Hub
    };
    // As Docker reads a reference: the first part is a registry only when
    // it has a dot or a port, or is `localhost` (else it is a Docker Hub
    // namespace).
    if !(first.contains('.') || first.contains(':') || first == "localhost") {
        return false;
    }
    let host = first.split(':').next().unwrap_or(first);
    host == "localhost" || !host.contains('.') || host.parse::<std::net::IpAddr>().is_ok()
}

/// The hosts `need` fits on, best first (ties by name, so the order is
/// stable).
pub fn rank(cands: &[Candidate], need: &Need, policy: Policy) -> Vec<usize> {
    let mut scored: Vec<(usize, f64)> = cands
        .iter()
        .enumerate()
        .filter_map(|(i, c)| c.score(need, policy).map(|s| (i, s)))
        .collect();
    scored.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| cands[a.0].name.cmp(&cands[b.0].name))
    });
    scored.into_iter().map(|(i, _)| i).collect()
}

/// Why each machine that was not chosen was skipped, in plain words (the
/// ones that fit are not listed): "Mac mini is arm64, not amd64", "box has
/// no KVM ...". Used to tell a user where their durable agent did not go.
pub fn skipped(cands: &[Candidate], need: &Need) -> Vec<String> {
    cands.iter().filter_map(|c| c.misfit(need)).collect()
}

/// Why nothing fits, for people: each host's reason.
pub fn why_nothing_fits(cands: &[Candidate], need: &Need) -> String {
    if cands.is_empty() {
        return "the cluster has no hosts (add one with `cua cluster invite`)".into();
    }
    cands
        .iter()
        .filter_map(|c| c.misfit(need))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Whether some host matches `need` but has no room for it now: then
/// the refusal is a capacity one (try later, free something, add a
/// machine), not "nothing matches".
pub fn nothing_has_room(cands: &[Candidate], need: &Need) -> bool {
    cands.iter().any(|c| c.lacks_room(need))
}

/// Memory for people: `256 MiB` under a GiB, else GiB with one decimal at
/// most (`4 GiB`, `1.5 GiB`).
fn memory_of(mb: u64) -> String {
    if mb < 1024 {
        return format!("{mb} MiB");
    }
    let g = (mb as f64 / 1024.0 * 10.0).round() / 10.0;
    if g.fract() == 0.0 {
        format!("{g:.0} GiB")
    } else {
        format!("{g:.1} GiB")
    }
}

/// CPUs from thousandths, one decimal at most.
fn cpus_of(millis: u64) -> String {
    let c = (millis as f64 / 100.0).round() / 10.0;
    if c.fract() == 0.0 {
        format!("{c:.0}")
    } else {
        format!("{c:.1}")
    }
}

/// The capacity refusal for people: one sentence that says what is short on
/// each host that matches but has no room, and the fix. `local` is what
/// this machine's Spaces hold, for the host named `local_name`.
pub fn no_room_message(
    cands: &[Candidate],
    need: &Need,
    local_name: &str,
    local: crate::sysinfo::Reserved,
) -> String {
    let ask = format!(
        "a {}-CPU, {} Space",
        cpus_of(u64::from(need.millicpus)),
        memory_of(need.memory_mb)
    );
    let mut parts = Vec::new();
    for c in cands.iter().filter(|c| c.lacks_room(need)) {
        let Some(s) = &c.status else { continue };
        let mut why = Vec::new();
        if c.free_millicpus() < i64::from(c.cpu_need(need)) {
            if c.name == local_name {
                why.push(format!(
                    "{} of {} CPUs reserved by {} Space{}",
                    cpus_of(u64::from(local.millicpus)),
                    cpus_of(u64::from(local.total_millicpus)),
                    local.spaces,
                    if local.spaces == 1 { "" } else { "s" }
                ));
            } else {
                why.push(format!(
                    "{} of {} CPUs free",
                    cpus_of(c.free_millicpus().max(0) as u64),
                    cpus_of(u64::from(s.millicpus_total))
                ));
            }
        }
        if c.free_memory_for(need) < c.memory_need(need) as i64 {
            why.push(format!(
                "{} of {} memory free",
                memory_of(c.free_memory_for(need).max(0) as u64),
                memory_of(s.memory_total_mb)
            ));
        }
        if why.is_empty() {
            why.push(c.misfit(need).unwrap_or_default());
        }
        parts.push((c.name.clone(), why.join(" and ")));
    }
    let fix = "fix: delete a Space, ask for less, or add a machine (`cua host setup` on another computer)";
    match parts.as_slice() {
        [(name, why)] if name == local_name => {
            format!("this machine has no room for {ask} now ({why}). {fix}")
        }
        [(name, why)] => format!("{name} has no room for {ask} now ({why}). {fix}"),
        _ => {
            let each = parts
                .iter()
                .map(|(n, w)| format!("{n}: {w}"))
                .collect::<Vec<_>>()
                .join("; ");
            format!("no machine has room for {ask} now ({each}). {fix}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(name: &str, cpu_free: u32, mem_free: u64) -> Candidate {
        Candidate {
            name: name.into(),
            ready: true,
            os: "linux".into(),
            status: Some(pb::HostNodeStatus {
                millicpus_total: 16000,
                millicpus_free: cpu_free,
                memory_total_mb: 32768,
                memory_free_mb: mem_free,
                kinds: vec!["container".into(), "vm".into()],
                runtimes: vec!["gvisor".into(), "runc".into(), "qemu".into()],
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn need(cpu: u32, mem: u64) -> Need {
        Need {
            millicpus: cpu,
            memory_mb: mem,
            ..Default::default()
        }
    }

    #[test]
    fn jobs_that_ask_for_services_skip_hosts_that_would_drop_them() {
        let mut new = host("new", 16000, 32768);
        if let Some(s) = new.status.as_mut() {
            s.job_services = true;
        }
        let old = host("old", 16000, 32768); // does not report job_services
        let hosts = vec![new, old];
        let plain = need(1000, 1024);
        assert_eq!(rank(&hosts, &plain, Policy::Spread).len(), 2);
        let svc = Need {
            services: true,
            ..plain
        };
        let ranked = rank(&hosts, &svc, Policy::Spread);
        assert_eq!(ranked.len(), 1);
        assert_eq!(hosts[ranked[0]].name, "new");
        let why = hosts[1].misfit(&svc).unwrap();
        assert!(why.contains("does not support job services"), "{why}");
    }

    #[test]
    fn work_from_a_space_never_goes_to_a_cloud() {
        let own = host("mini", 16000, 32768);
        let modal = Candidate {
            elastic: true,
            provider: "modal".into(),
            ..host("modal", 16000, 32768)
        };
        // Elastic alone, and a machine added in a cloud, are cloud too.
        let elastic = Candidate {
            elastic: true,
            ..host("burst", 16000, 32768)
        };
        let aws = Candidate {
            provider: "aws".into(),
            ..host("c7g-1", 16000, 32768)
        };
        let clouds = vec![modal, elastic, aws];
        for on in ["", "modal", "burst", "c7g-1", "cloud:aws", "cloud:modal"] {
            let owners = Need {
                on: on.into(),
                ..need(1000, 1024)
            };
            assert!(!rank(&clouds, &owners, Policy::Spread).is_empty(), "{on}");
            let spaces = Need {
                no_cloud: true,
                ..owners
            };
            for policy in [Policy::Spread, Policy::Pack, Policy::Durable] {
                assert!(rank(&clouds, &spaces, policy).is_empty(), "{on}");
            }
            // Not a matter of room: nothing to wait for there.
            assert!(!nothing_has_room(&clouds, &spaces), "{on}");
        }
        let spaces = Need {
            no_cloud: true,
            ..need(1000, 1024)
        };
        let mut all = clouds;
        all.push(own);
        let ranked = rank(&all, &spaces, Policy::Spread);
        assert_eq!(ranked, [3], "only the owner's own machine");
        // A machine that takes only work naming it does, unless it is all the
        // owner has here; that opens it to nothing else.
        all[3].pinned = true;
        assert!(rank(&all, &spaces, Policy::Spread).is_empty());
        all[3].last_own = true;
        assert_eq!(rank(&all, &spaces, Policy::Spread), [3]);
        assert!(!rank(&all, &need(1000, 1024), Policy::Spread).contains(&3));
    }

    #[test]
    fn dedicated_hosts_and_accelerators_narrow_the_hosts() {
        let mut mac = host("mac", 16000, 32768);
        if let Some(s) = mac.status.as_mut() {
            s.accelerators = vec!["apple:M2 Max:38-core GPU:96 GB".into()];
        }
        let mut gpu = host("gpu", 16000, 32768);
        if let Some(s) = gpu.status.as_mut() {
            s.kinds.push("machine".into());
            s.dedicated = true;
            s.accelerators = vec!["nvidia:L4:23 GB".into()];
        }
        let plain = host("plain", 16000, 32768);
        let hosts = vec![mac, gpu, plain];
        let names = |n: &Need| -> Vec<&str> {
            let mut v: Vec<&str> = rank(&hosts, n, Policy::Spread)
                .into_iter()
                .map(|i| hosts[i].name.as_str())
                .collect();
            v.sort();
            v
        };
        // The removed native kind goes nowhere.
        let process = Need {
            kind: "process".into(),
            ..need(1000, 1024)
        };
        assert!(names(&process).is_empty());
        assert!(
            hosts[0]
                .misfit(&process)
                .unwrap()
                .contains("every job runs in a Space")
        );
        // A machine's own Space only where the machine is dedicated.
        let machine = Need {
            kind: "machine".into(),
            ..need(1000, 1024)
        };
        assert_eq!(names(&machine), ["gpu"]);
        assert!(hosts[0].misfit(&machine).unwrap().contains("not dedicated"));
        // Any kind (the host picks): every host, narrowed by accelerator.
        let auto = need(1000, 1024);
        assert_eq!(names(&auto), ["gpu", "mac", "plain"]);
        let any_gpu = Need {
            accelerator: "gpu".into(),
            ..auto.clone()
        };
        assert_eq!(names(&any_gpu), ["gpu", "mac"]);
        let apple = Need {
            accelerator: "apple".into(),
            ..auto.clone()
        };
        assert_eq!(names(&apple), ["mac"]);
        let nvidia = Need {
            accelerator: "nvidia".into(),
            ..auto
        };
        assert_eq!(names(&nvidia), ["gpu"]);
        assert!(hosts[0].misfit(&nvidia).unwrap().contains("apple:M2 Max"));
    }

    #[test]
    fn a_gpu_job_is_not_sent_where_the_video_memory_is_taken() {
        let mut busy = host("busy", 16000, 32768);
        if let Some(s) = busy.status.as_mut() {
            s.accelerators = vec!["nvidia:L4:24 GB:6 GB free".into()];
        }
        let mut free = host("free", 16000, 32768);
        if let Some(s) = free.status.as_mut() {
            s.accelerators = vec!["nvidia:L4:24 GB:22 GB free".into()];
        }
        let hosts = vec![busy, free];
        let want = Need {
            accelerator: "nvidia:16GB".into(),
            ..need(1000, 1024)
        };
        let ranked: Vec<&str> = rank(&hosts, &want, Policy::Spread)
            .into_iter()
            .map(|i| hosts[i].name.as_str())
            .collect();
        assert_eq!(ranked, ["free"]);
        assert!(hosts[0].misfit(&want).unwrap().contains("6 GB free"));
        // What the scheduler already sent there since the report counts too.
        let mut sent = hosts[1].clone();
        sent.pending_vram_mb = 10 * 1024;
        assert!(sent.misfit(&want).is_some(), "22 - 10 GB leaves 12 GB");
        // No memory asked: a busy GPU is still a GPU.
        let any = Need {
            accelerator: "nvidia".into(),
            ..need(1000, 1024)
        };
        assert!(hosts[0].misfit(&any).is_none());
    }

    #[test]
    fn spread_prefers_the_least_loaded_and_pack_the_most() {
        let hosts = vec![
            host("busy", 2000, 4096),
            host("idle", 16000, 32768),
            host("half", 8000, 16384),
        ];
        let n = need(1000, 1024);
        let spread: Vec<&str> = rank(&hosts, &n, Policy::Spread)
            .into_iter()
            .map(|i| hosts[i].name.as_str())
            .collect();
        assert_eq!(spread, ["idle", "half", "busy"]);
        let pack: Vec<&str> = rank(&hosts, &n, Policy::Pack)
            .into_iter()
            .map(|i| hosts[i].name.as_str())
            .collect();
        assert_eq!(pack, ["busy", "half", "idle"]);
    }

    /// A host with a ready warm-pool member of the shape goes first, even
    /// when it is busier; one with a member of another shape does not.
    #[test]
    fn a_ready_warm_member_wins_over_free_room() {
        let shape = warm_key("ghcr.io/trycua/linux:24.04-slim", "auto", "", 0, 0);
        assert_eq!(shape, "ghcr.io/trycua/linux:24.04-slim||||");
        assert_eq!(warm_key("img", "vm", "qemu", 4, 8192), "img|vm|qemu|4|8192");
        let mut warm = host("warm", 4000, 8192);
        warm.status.as_mut().unwrap().warm = [(shape.clone(), 2)].into();
        let mut other = host("other-shape", 8000, 16384);
        other.status.as_mut().unwrap().warm = [("other|vm|||".to_string(), 3)].into();
        let idle = host("idle", 16000, 32768);
        let hosts = vec![idle, other, warm];
        let n = Need {
            shape,
            ..need(1000, 1024)
        };
        let order: Vec<&str> = rank(&hosts, &n, Policy::Spread)
            .into_iter()
            .map(|i| hosts[i].name.as_str())
            .collect();
        assert_eq!(order, ["warm", "idle", "other-shape"]);
        // Warm or not, a host where it does not fit is left out.
        let big = Need {
            memory_mb: 9000,
            ..n.clone()
        };
        assert!(!rank(&hosts, &big, Policy::Spread).contains(&2));
    }

    #[test]
    fn hosts_that_do_not_fit_are_left_out_with_a_reason() {
        let mut microvm = host("fc", 16000, 32768);
        microvm
            .status
            .as_mut()
            .unwrap()
            .kinds
            .push("microvm".into());
        let mut draining = host("drain", 16000, 32768);
        draining.status.as_mut().unwrap().draining = true;
        let mut down = host("down", 16000, 32768);
        down.ready = false;
        let mac = Candidate {
            os: "macos".into(),
            ..host("mac", 16000, 32768)
        };
        let full = host("full", 500, 32768);
        let hosts = vec![microvm, draining, down, mac, full];
        let n = Need {
            kind: "microvm".into(),
            ..need(1000, 1024)
        };
        let fit: Vec<&str> = rank(&hosts, &n, Policy::Spread)
            .into_iter()
            .map(|i| hosts[i].name.as_str())
            .collect();
        assert_eq!(fit, ["fc"]);
        let macos = Need {
            host_os: "macos".into(),
            ..need(1000, 1024)
        };
        assert_eq!(rank(&hosts, &macos, Policy::Spread), vec![3]);
        // Architecture: an arm64 job goes only to an aarch64 host.
        let mut arm = host("arm", 16000, 32768);
        arm.status.as_mut().unwrap().arch = "aarch64".into();
        let mut x86 = host("x86", 16000, 32768);
        x86.status.as_mut().unwrap().arch = "x86_64".into();
        let both = vec![arm, x86];
        let a = Need {
            arch: "arm64".into(),
            ..need(1000, 1024)
        };
        assert_eq!(rank(&both, &a, Policy::Spread), vec![0]);
        assert!(both[1].misfit(&a).unwrap().contains("x86_64, not arm64"));
        let why = why_nothing_fits(&hosts[1..], &n);
        assert!(why.contains("drain is draining"), "{why}");
        assert!(why.contains("down is not ready"), "{why}");
        assert!(why.contains("does not create microvm"), "{why}");
    }

    #[test]
    fn pending_dispatches_count_against_free_capacity() {
        let mut h = host("a", 2000, 32768);
        assert!(h.misfit(&need(1000, 512)).is_none());
        h.pending_millicpus = 1500;
        assert!(h.misfit(&need(1000, 512)).unwrap().contains("CPU"));
        h.pending_millicpus = 0;
        h.status.as_mut().unwrap().jobs_max = 3;
        h.status.as_mut().unwrap().jobs_running = 2;
        h.pending_jobs = 1;
        assert!(h.misfit(&need(1, 1)).unwrap().contains("most jobs"));
    }

    #[test]
    fn a_private_image_never_goes_to_elastic_capacity() {
        assert!(super::image_is_private(
            "172.31.39.35:5000/trycua/linux:24.04"
        ));
        assert!(super::image_is_private("localhost:5000/x:1"));
        assert!(super::image_is_private("myregistry:5000/x:1"));
        assert!(!super::image_is_private("someuser/x:1"));
        assert!(!super::image_is_private("ghcr.io/trycua/linux:24.04-slim"));
        assert!(!super::image_is_private("ubuntu:24.04"));
        let mut modal = host("modal", 64_000, 1 << 20);
        modal.elastic = true;
        let mut need = need(1000, 1024);
        need.private_image = true;
        assert!(modal.misfit(&need).unwrap().contains("your own network"));
        need.private_image = false;
        assert!(modal.misfit(&need).is_none());
    }

    #[test]
    fn elastic_capacity_comes_after_hosts_unless_named() {
        let mut modal = host("modal", 64000, 1 << 20);
        modal.elastic = true;
        let hosts = vec![modal, host("mini", 1000, 2048)];
        let n = need(1000, 1024);
        assert_eq!(rank(&hosts, &n, Policy::Spread), vec![1, 0]);
        // The host is full: the job goes to the provider.
        let full = need(2000, 1024);
        assert_eq!(rank(&hosts, &full, Policy::Spread), vec![0]);
        // Asked for by name: only it.
        let named = Need {
            on: "modal".into(),
            ..need(1000, 1024)
        };
        assert_eq!(rank(&hosts, &named, Policy::Spread), vec![0]);
        assert!(hosts[1].misfit(&named).unwrap().contains("is not modal"));
    }

    /// `cloud:aws` goes to hosts that cloud supplied, and to no other host.
    #[test]
    fn a_cloud_pin_matches_only_that_clouds_hosts() {
        let mut aws = host("aws-1", 8000, 8192);
        aws.provider = "aws".into();
        let mut hz = host("hetzner-1", 8000, 8192);
        hz.provider = "hetzner".into();
        let mut local = host("mini", 8000, 8192);
        local.pinned = true;
        let hosts = vec![aws, hz, local];
        let n = Need {
            on: "cloud:aws".into(),
            ..need(1000, 1024)
        };
        assert_eq!(rank(&hosts, &n, Policy::Spread), vec![0]);
        assert!(hosts[1].misfit(&n).unwrap().contains("not a aws host"));
        assert!(hosts[2].misfit(&n).is_some());
        // Not a pin: `cloud:` alone names a host called that.
        assert_eq!(cloud_pin("cloud:"), None);
        assert_eq!(cloud_pin("aws-1"), None);
    }

    /// A `vm` Space on a host that measures its VMs: its vCPUs share host
    /// CPUs by the host's overcommit, and it needs what a VM there uses
    /// (copy-on-write forks share their snapshot) out of the measured VM
    /// memory, not its whole guest RAM out of the reservations.
    #[test]
    fn vm_spaces_use_measured_vm_memory_and_vcpu_overcommit() {
        let vm = |cpu: u32, mem: u64| Need {
            kind: "vm".into(),
            ..need(cpu, mem)
        };
        // 12 CPUs, reservations exhausted, but 20 GiB of VM memory free and
        // VMs of ~300 MiB each.
        let mut mac = host("mac", 1000, 0);
        {
            mac.status.as_mut().unwrap().measured = Some(pb::HostMeasured {
                vcpu_overcommit: 8.0,
                vm_memory_known: true,
                vm_memory_free_mb: 20 * 1024,
                vm_typical_mb: 300,
                ..Default::default()
            });
        }
        assert_eq!(mac.cpu_need(&vm(2000, 4096)), 250);
        assert_eq!(mac.memory_need(&vm(2000, 4096)), 300);
        assert!(mac.misfit(&vm(2000, 4096)).is_none());
        // A container still needs its reservation.
        assert!(
            mac.misfit(&need(500, 1024))
                .unwrap()
                .contains("memory free")
        );
        // Pending VMs count against the measured memory.
        mac.pending_memory_mb = 20 * 1024 - 200;
        let why = mac.misfit(&vm(1000, 1024)).unwrap();
        assert!(why.contains("not enough VM memory free (200 MiB"), "{why}");
        mac.pending_memory_mb = 0;
        // No measurement: the whole guest RAM, unscaled CPU.
        let plain = host("plain", 1000, 0);
        assert_eq!(plain.cpu_need(&vm(2000, 4096)), 2000);
        assert!(plain.misfit(&vm(2000, 4096)).is_some());
        // Pressure: critical refuses, warn ranks last.
        let mut hot = host("hot", 16000, 32768);
        hot.status.as_mut().unwrap().measured = Some(pb::HostMeasured {
            memory_pressure: 2,
            ..Default::default()
        });
        assert!(hot.misfit(&need(1000, 1024)).unwrap().contains("critical"));
        let mut warm = host("warm", 16000, 32768);
        warm.status.as_mut().unwrap().measured = Some(pb::HostMeasured {
            memory_pressure: 1,
            ..Default::default()
        });
        let hosts = vec![warm, host("calm", 8000, 16384)];
        assert_eq!(rank(&hosts, &need(1000, 1024), Policy::Spread), vec![1, 0]);
    }

    #[test]
    fn memory_pressure_allows_warn_and_reports_mib_on_critical() {
        let mut warn = host("box", 16000, 32768);
        warn.status.as_mut().unwrap().memory_total_mb = 7_990;
        warn.status.as_mut().unwrap().measured = Some(pb::HostMeasured {
            memory_available_mb: 6_550,
            memory_pressure: 1,
            ..Default::default()
        });
        assert_eq!(warn.misfit(&need(1000, 1024)), None);

        let mut crit = host("box", 16000, 32768);
        crit.status.as_mut().unwrap().memory_total_mb = 7_990;
        crit.status.as_mut().unwrap().measured = Some(pb::HostMeasured {
            memory_available_mb: 600,
            memory_pressure: 2,
            ..Default::default()
        });
        let why = crit.misfit(&need(1000, 1024)).unwrap();
        assert!(
            why.starts_with("box's memory pressure is critical"),
            "{why}"
        );
        assert_eq!(
            why,
            "box's memory pressure is critical (600 of 7990 MiB available)"
        );

        let mut unknown_total = host("box", 16000, 32768);
        unknown_total.status.as_mut().unwrap().memory_total_mb = 0;
        unknown_total.status.as_mut().unwrap().measured = Some(pb::HostMeasured {
            memory_available_mb: 0,
            memory_pressure: 2,
            ..Default::default()
        });
        assert_eq!(
            unknown_total.misfit(&need(1000, 1024)).as_deref(),
            Some("box's memory pressure is critical")
        );
    }

    #[test]
    fn a_host_without_a_report_goes_last() {
        let hosts = vec![
            Candidate {
                name: "old".into(),
                ready: true,
                ..Default::default()
            },
            host("new", 1000, 1024),
        ];
        assert_eq!(rank(&hosts, &need(500, 512), Policy::Spread), vec![1, 0]);
        let mv = Need {
            kind: "microvm".into(),
            ..need(1, 1)
        };
        assert!(hosts[0].misfit(&mv).is_some());
    }

    #[test]
    fn load_only_lowers_the_score_and_never_misfits() {
        let mut busy = host("busy", 16000, 32768);
        busy.busy = 1.0;
        let idle = host("idle", 16000, 32768);
        let n = need(2000, 4096);
        // Fully loaded, still fits; ranks after an idle twin.
        assert!(busy.misfit(&n).is_none());
        let hosts = vec![busy.clone(), idle];
        assert_eq!(rank(&hosts, &n, Policy::Spread), vec![1, 0]);
        // Alone, it is the only choice.
        assert_eq!(rank(&[busy.clone()], &n, Policy::Spread), vec![0]);
        // Load does not outweigh a real difference in room.
        let roomy = vec![busy, host("tight", 4000, 32768)];
        assert_eq!(rank(&roomy, &n, Policy::Spread), vec![0, 1]);
    }

    #[test]
    fn no_room_is_told_apart_from_no_match() {
        let hosts = vec![host("this machine", 1000, 32768)];
        let n = need(2000, 4096);
        assert!(hosts[0].lacks_room(&n));
        assert!(nothing_has_room(&hosts, &n));
        // A kind the host never creates is a mismatch, not capacity.
        let mv = Need {
            kind: "microvm".into(),
            ..need(1000, 1024)
        };
        assert!(!nothing_has_room(&hosts, &mv));
        // A different host name is a mismatch too.
        let named = Need {
            on: "elsewhere".into(),
            ..n.clone()
        };
        assert!(!nothing_has_room(&hosts, &named));
        // A host that is not ready is not "no room".
        let mut down = host("down", 1000, 1024);
        down.ready = false;
        assert!(!nothing_has_room(&[down], &n));
        // Fits: neither.
        assert!(!nothing_has_room(&[host("big", 16000, 32768)], &n));
    }

    #[test]
    fn the_capacity_message_names_what_is_short_and_the_fix() {
        let local = crate::sysinfo::Reserved {
            millicpus: 6000,
            memory_mb: 20480,
            spaces: 5,
            total_millicpus: 16000,
        };
        let hosts = vec![host("this machine", 10000, 1024)];
        let m = no_room_message(&hosts, &need(2000, 4096), "this machine", local);
        assert_eq!(
            m,
            "this machine has no room for a 2-CPU, 4 GiB Space now (1 GiB of 32 GiB memory free). \
             fix: delete a Space, ask for less, or add a machine (`cua host setup` on another computer)"
        );
        let hosts = vec![host("this machine", 1500, 32768)];
        let m = no_room_message(&hosts, &need(2000, 4096), "this machine", local);
        assert!(m.starts_with(
            "this machine has no room for a 2-CPU, 4 GiB Space now (6 of 16 CPUs reserved by 5 Spaces). fix:"
        ));
        let hosts = vec![host("this machine", 1500, 32768), host("box", 0, 32768)];
        let m = no_room_message(&hosts, &need(2000, 4096), "this machine", local);
        assert!(m.starts_with("no machine has room for a 2-CPU, 4 GiB Space now (this machine: "));
        assert!(m.contains("box: 0 of 16 CPUs free"), "{m}");
    }

    #[test]
    fn the_capacity_message_counts_a_vm_as_the_host_does() {
        // 4 vCPUs take 2 CPUs here, so only VM memory is short.
        let mut h = host("box", 3000, 32768);
        if let Some(s) = h.status.as_mut() {
            s.measured = Some(pb::HostMeasured {
                vcpu_overcommit: 2.0,
                vm_memory_known: true,
                vm_memory_free_mb: 512,
                ..Default::default()
            });
        }
        let n = Need {
            kind: "vm".into(),
            ..need(4000, 4096)
        };
        assert!(h.lacks_room(&n));
        let m = no_room_message(&[h], &n, "this machine", Default::default());
        assert!(m.contains("512 MiB of 32 GiB memory free"), "{m}");
        assert!(!m.contains("CPUs free"), "{m}");
    }

    // ---- durable drives follow reliability ---------------------------------

    use crate::reliability::Facts;

    fn machine(name: &str, cpu_free: u32, f: Option<Facts>) -> Candidate {
        Candidate {
            reliability: f,
            ..host(name, cpu_free, 16384)
        }
    }

    fn laptop(on_battery: bool, user_active: bool) -> Facts {
        Facts {
            has_battery: true,
            on_battery,
            battery_pct: Some(90),
            user_active,
            ..Default::default()
        }
    }

    #[test]
    fn a_durable_drive_goes_to_the_machine_least_likely_to_stop() {
        let cands = [
            // The laptop the user is typing on, and the emptiest machine.
            machine("macbook", 16000, Some(laptop(false, true))),
            machine("studio", 8000, Some(Facts::default())),
            machine("old-air", 15000, Some(laptop(true, false))),
        ];
        let n = need(2000, 4096);
        // Spread alone would pick the emptiest (the laptop in use).
        let spread = rank(&cands, &n, Policy::Spread);
        assert_eq!(cands[spread[0]].name, "macbook");
        let durable = rank(&cands, &n, Policy::Durable);
        let names: Vec<_> = durable.iter().map(|i| cands[*i].name.as_str()).collect();
        assert_eq!(names, ["studio", "old-air", "macbook"]);
    }

    #[test]
    fn capacity_still_gates_a_durable_drive() {
        let cands = [
            machine("studio", 500, Some(Facts::default())), // no room
            machine("macbook", 16000, Some(laptop(false, false))),
        ];
        let d = rank(&cands, &need(2000, 4096), Policy::Durable);
        assert_eq!(d.len(), 1);
        assert_eq!(cands[d[0]].name, "macbook");
    }

    #[test]
    fn the_only_machine_is_used_even_if_it_is_the_laptop_in_use() {
        let cands = [machine("macbook", 16000, Some(laptop(true, true)))];
        assert_eq!(rank(&cands, &need(2000, 4096), Policy::Durable), vec![0]);
    }

    #[test]
    fn a_machine_that_does_not_say_scores_between_plugged_and_battery() {
        let cands = [
            machine("unknown", 16000, None),
            machine("plugged", 16000, Some(laptop(false, false))),
            machine("battery", 16000, Some(laptop(true, false))),
        ];
        let d = rank(&cands, &need(2000, 4096), Policy::Durable);
        let names: Vec<_> = d.iter().map(|i| cands[*i].name.as_str()).collect();
        assert_eq!(names, ["plugged", "unknown", "battery"]);
        assert_eq!(Policy::parse("durable"), Some(Policy::Durable));
    }

    // ---- mixed architectures, KVM on and off, BYOC linked or not ---------

    fn node(
        name: &str,
        arch: &str,
        os: &str,
        kinds: &[&str],
        elastic: bool,
        f: Facts,
    ) -> Candidate {
        Candidate {
            name: name.into(),
            ready: true,
            os: os.into(),
            elastic,
            reliability: Some(f),
            status: Some(pb::HostNodeStatus {
                millicpus_total: 8000,
                millicpus_free: 8000,
                memory_total_mb: 16384,
                memory_free_mb: 16384,
                arch: arch.into(),
                kinds: kinds.iter().map(|k| k.to_string()).collect(),
                runtimes: vec!["gvisor".into(), "runc".into()],
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn a_mixed_cluster_places_durable_work_by_arch_kvm_and_kind_and_says_why() {
        let always_on = Facts::default();
        let cands = [
            node(
                "mac-studio",
                "aarch64",
                "macos",
                &["container", "vm", "microvm"],
                false,
                always_on.clone(),
            ),
            node(
                "linux-box",
                "x86_64",
                "linux",
                &["container"],
                false,
                always_on.clone(),
            ),
            node(
                "kvm-box",
                "x86_64",
                "linux",
                &["container", "microvm"],
                false,
                Facts {
                    has_battery: false,
                    ..always_on.clone()
                },
            ),
            node(
                "cloud-arm",
                "aarch64",
                "linux",
                &["container", "microvm"],
                true,
                always_on.clone(),
            ),
            node(
                "macbook",
                "aarch64",
                "macos",
                &["container", "vm", "microvm"],
                false,
                laptop(false, true),
            ),
        ];
        // A microVM wants KVM or Containerization: the box without it is
        // skipped with the reason, and the elastic cloud machine goes last.
        let mut need = need(2000, 4096);
        need.kind = "microvm".into();
        let order = rank(&cands, &need, Policy::Durable);
        let names: Vec<_> = order.iter().map(|i| cands[*i].name.as_str()).collect();
        assert_eq!(&names[..2], ["kvm-box", "mac-studio"], "{names:?}");
        assert!(!names.contains(&"linux-box"));
        let why = skipped(&cands, &need);
        assert!(
            why.iter()
                .any(|w| w.contains("linux-box") && w.contains("KVM") && w.contains("gVisor")),
            "{why:?}"
        );
        // An amd64-only workload skips the arm machines and says so.
        let mut amd = need.clone();
        amd.kind = "container".into();
        amd.arch = "amd64".into();
        let order = rank(&cands, &amd, Policy::Durable);
        let names: Vec<_> = order.iter().map(|i| cands[*i].name.as_str()).collect();
        assert_eq!(names, ["kvm-box", "linux-box"], "{names:?}");
        let why = skipped(&cands, &amd);
        assert!(
            why.iter()
                .any(|w| w.contains("mac-studio") && w.contains("amd64")),
            "{why:?}"
        );
        // No arch asked: every machine that fits is a candidate, the most
        // reliable always-on machines first and the laptop in use last.
        amd.arch = String::new();
        let order = rank(&cands, &amd, Policy::Durable);
        let names: Vec<_> = order.iter().map(|i| cands[*i].name.as_str()).collect();
        assert_eq!(names.first().copied(), Some("kvm-box"));
        assert_eq!(names.last().copied(), Some("macbook"));
    }
}
