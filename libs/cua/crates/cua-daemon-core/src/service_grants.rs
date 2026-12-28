//! Credentials for one service of one Space through the daemon's loopback
//! passthrough.
//!
//! A service endpoint is handed to clients the daemon does not control (an
//! MCP client, an SDK), which send its headers to whatever the Space
//! answers. So it never carries the daemon's own bearer: it carries a random
//! token that is good for requests under that service's route and nothing
//! else, for as long as the Space keeps running. Stopping, suspending or
//! deleting the Space ends it, whoever did that ([`RunMark`]).

use std::{collections::HashMap, sync::Mutex};

/// What every service token starts with, so the passthrough can tell one
/// (live or ended) from a credential meant for the service itself.
pub const TOKEN_PREFIX: &str = "cua_svc_";

/// Which run of a Space a grant was made for. It compares unequal once the
/// Space was stopped, suspended, deleted or created again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RunMark {
    /// Which sandbox the persisted state describes.
    pub incarnation: crate::runtime::Incarnation,
    /// Stops recorded in that state, by any process.
    pub stops: u64,
    /// Times this runtime ended the Space's run (Spaces with no local state).
    pub ends: u64,
}

struct Grant {
    token: String,
    /// The Space's qualified ref.
    key: String,
    run: RunMark,
}

/// The live grants, by the route prefix each one opens.
#[derive(Default)]
pub(crate) struct ServiceGrants {
    by_prefix: Mutex<HashMap<String, Grant>>,
}

impl ServiceGrants {
    /// The token of `prefix` (a service route, without a trailing slash) for
    /// this run of `key`: the one already out, else a new one.
    pub(crate) fn issue(&self, prefix: &str, key: &str, run: RunMark) -> String {
        let mut grants = self.by_prefix.lock().unwrap();
        grants.retain(|_, g| g.key != key || g.run == run);
        grants
            .entry(prefix.to_string())
            .or_insert_with(|| Grant {
                token: format!("{TOKEN_PREFIX}{}", crate::random_token()),
                key: key.to_string(),
                run,
            })
            .token
            .clone()
    }

    /// Whether `token` opens `prefix` now. `run_of` says which run the Space
    /// is in; a grant from another run is dropped.
    pub(crate) fn admits(
        &self,
        prefix: &str,
        token: &str,
        run_of: impl FnOnce(&str) -> RunMark,
    ) -> bool {
        let (key, run) = {
            let grants = self.by_prefix.lock().unwrap();
            match grants.get(prefix) {
                Some(g) if constant_time_eq(g.token.as_bytes(), token.as_bytes()) => {
                    (g.key.clone(), g.run.clone())
                }
                _ => return false,
            }
        };
        if run_of(&key) == run {
            return true;
        }
        self.by_prefix
            .lock()
            .unwrap()
            .retain(|_, g| g.key != key || g.run != run);
        false
    }

    /// Ends every grant of a Space.
    pub(crate) fn revoke(&self, key: &str) {
        self.by_prefix.lock().unwrap().retain(|_, g| g.key != key);
    }
}

/// Compares without telling where two equally long inputs differ.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::Incarnation;

    const MCP: &str = "/v1/sandboxes/local:box/svc/mcp";
    const WEB: &str = "/v1/sandboxes/local:box/svc/web";

    fn run(stops: u64) -> RunMark {
        RunMark {
            incarnation: Incarnation::Is("a".into()),
            stops,
            ends: 0,
        }
    }

    #[test]
    fn a_token_opens_only_its_own_route() {
        let g = ServiceGrants::default();
        let mcp = g.issue(MCP, "local:box", run(0));
        let web = g.issue(WEB, "local:box", run(0));
        assert_ne!(mcp, web);
        assert!(mcp.starts_with(TOKEN_PREFIX));
        assert_eq!(mcp, g.issue(MCP, "local:box", run(0)), "one token per run");
        assert!(g.admits(MCP, &mcp, |_| run(0)));
        assert!(!g.admits(WEB, &mcp, |_| run(0)));
        assert!(!g.admits("/mcp", &mcp, |_| run(0)));
        assert!(!g.admits(MCP, "", |_| run(0)));
    }

    #[test]
    fn a_token_ends_with_the_run_it_was_made_for() {
        let g = ServiceGrants::default();
        let old = g.issue(MCP, "local:box", run(0));
        assert!(!g.admits(MCP, &old, |_| run(1)));
        assert!(!g.admits(MCP, &old, |_| run(0)), "it does not come back");
        let new = g.issue(MCP, "local:box", run(1));
        assert_ne!(old, new);
        assert!(!g.admits(MCP, &old, |_| run(1)));
        assert!(g.admits(MCP, &new, |_| run(1)));
        g.revoke("local:other");
        assert!(g.admits(MCP, &new, |_| run(1)));
        g.revoke("local:box");
        assert!(!g.admits(MCP, &new, |_| run(1)));
    }
}
