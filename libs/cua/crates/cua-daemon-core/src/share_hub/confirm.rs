//! The user's confirmation before anything of this computer or its Spaces
//! goes to other people: every team and public share, every approval of a
//! waiting one, and the settings that let agents share without asking.
//!
//! It is the confirmation sharing a whole Space asks for
//! ([`cua_spaces::share::ShareConsent`]: Touch ID, Windows Hello or the
//! login password, asked by the daemon). It depends only on what is shared,
//! never on who called: the CLI, the SDK and an agent's MCP server reach the
//! daemon alike, so a caller's word that it is a person proves nothing.

use super::*;
use cua_share::route::ShareSettings;

/// Asks the user to confirm `reason`; `Ok` only when they just did.
/// Declined, timed out, failed or nobody to ask: `PermissionDenied`, or the
/// prompt's own error.
pub(super) async fn ask(rt: &Runtime, reason: String) -> Result<()> {
    if !rt.spaces().has_share_consent() {
        return Err(Error::PermissionDenied(
            "not shared: team and public shares need your confirmation, and this cua daemon cannot ask for it. Use the Cua app's daemon, or share privately".into(),
        ));
    }
    Ok(rt.spaces().confirm_share(reason).await?)
}

/// `s` as the prompt can show it: characters that would break its line or
/// reorder it are escaped, so a file name cannot disguise itself.
fn shown(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        let hidden = c.is_control()
            || matches!(c, '\u{61c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}' | '\u{feff}');
        if hidden {
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    out
}

fn what(target: &Target) -> String {
    match target {
        Target::Port { port } => format!("port {port} of this computer (localhost:{port})"),
        Target::SpacePort { space, port } => format!("port {port} of the Space {}", shown(space)),
        Target::File { path } => format!("the file {}", shown(&path.to_string_lossy())),
        Target::Dir { path } => format!(
            "the folder {} and everything in it",
            shown(&path.to_string_lossy())
        ),
    }
}

fn lasts(ttl: Option<Duration>) -> String {
    match ttl {
        Some(t) => format!("for {}", humantime::format_duration(t)),
        None => "until you stop it".into(),
    }
}

fn asked_by(from: Option<&str>) -> String {
    from.map(|space| format!(" (asked for by an agent in {})", shown(space)))
        .unwrap_or_default()
}

/// The prompt of a link. Who and how long come first: a long path may be
/// cut off at the end. `from`: the Space whose agent asked.
pub(super) fn web_reason(
    target: &Target,
    access: Access,
    ttl: Option<Duration>,
    from: Option<&str>,
) -> String {
    let who = match access {
        Access::Private => "privately, with your own devices",
        Access::Team => "with your team",
        Access::Public => "publicly, with anyone who has the link",
    };
    format!(
        "share {who}, {}: {}{}",
        lasts(ttl),
        what(target),
        asked_by(from)
    )
}

/// The prompt of a public TCP share. `from`: the Space whose agent asked,
/// and whether its agents may share without asking from now on, which comes
/// first: names and allowlists may be cut off at the end.
pub(super) fn tcp_reason(
    target: &Target,
    ttl: Duration,
    allow: &[String],
    from: Option<(&str, bool)>,
) -> String {
    let who = if allow.is_empty() {
        "anyone who has the address".to_string()
    } else {
        allow.join(", ")
    };
    let always = match from {
        Some((_, true)) => {
            "let agents in the asking Space share publicly without asking from now on, and "
        }
        _ => "",
    };
    format!(
        "{always}share publicly over TCP, with {who}, {}: {}{}",
        lasts(Some(ttl)),
        what(target),
        asked_by(from.map(|(space, _)| space))
    )
}

/// The prompt a settings change needs, if it lets more agents share
/// publicly without asking, lets more people reach what they share that
/// way, or agrees to a share edge's cost. What changes comes first, the
/// names after it: they may be long, and the end may be cut off.
pub(super) fn settings_reason(old: &ShareSettings, new: &ShareSettings) -> Option<String> {
    let added = |old: &[String], new: &[String]| -> Vec<String> {
        new.iter()
            .filter(|s| !old.contains(s))
            .map(|s| shown(s))
            .collect()
    };
    let mut changes = Vec::new();
    let mut names = Vec::new();
    if old.approve_agent_shares && !new.approve_agent_shares {
        changes.push("let agents in every Space share publicly without asking you");
    }
    let spaces = added(&old.always_allow_spaces, &new.always_allow_spaces);
    if !spaces.is_empty() {
        changes
            .push("always let agents in the Spaces named here share publicly without asking you");
        names.push(format!("Spaces {}", spaces.join(", ")));
    }
    if new.agents_share_unasked() && new.lets_more_connect(old) {
        if new.default_allow.is_empty() {
            changes.push("let anyone connect to what agents share without asking you");
        } else {
            changes.push("let more addresses connect to what agents share without asking you");
            names.push(format!("addresses {}", new.default_allow.join(", ")));
        }
    }
    let clouds = added(&old.edge_consent, &new.edge_consent);
    if !clouds.is_empty() {
        changes.push("let shares create a paid server in your cloud account without asking you");
        names.push(format!("clouds {}", clouds.join(", ")));
    }
    if changes.is_empty() {
        return None;
    }
    let mut out = changes.join(", and ");
    if !names.is_empty() {
        out.push_str(": ");
        out.push_str(&names.join("; "));
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_prompt_names_who_how_long_and_exactly_what() {
        let file = Target::File {
            path: "/home/ada/.config/app/key.pem".into(),
        };
        let hour = Some(Duration::from_secs(3600));
        assert_eq!(
            web_reason(&file, Access::Public, hour, None),
            "share publicly, with anyone who has the link, for 1h: the file /home/ada/.config/app/key.pem"
        );
        assert_eq!(
            web_reason(&Target::Port { port: 3000 }, Access::Team, None, None),
            "share with your team, until you stop it: port 3000 of this computer (localhost:3000)"
        );
        let mc = Target::SpacePort {
            space: "local:mc".into(),
            port: 25565,
        };
        assert_eq!(
            tcp_reason(&mc, Duration::from_secs(600), &[], None),
            "share publicly over TCP, with anyone who has the address, for 10m: port 25565 of the Space local:mc"
        );
        let r = tcp_reason(
            &mc,
            Duration::from_secs(600),
            &["203.0.113.7/32".into()],
            Some(("local:mc", true)),
        );
        assert!(r.contains("with 203.0.113.7/32, for 10m"), "{r}");
        assert!(r.contains("asked for by an agent in local:mc"), "{r}");
        assert!(r.contains("without asking from now on"), "{r}");
        assert_eq!(
            web_reason(&mc, Access::Public, hour, Some("local:mc")),
            "share publicly, with anyone who has the link, for 1h: port 25565 of the Space local:mc (asked for by an agent in local:mc)"
        );
    }

    #[test]
    fn a_long_name_cannot_push_what_matters_off_the_prompt() {
        let long = "x".repeat(4000);
        let target = Target::SpacePort {
            space: long.clone(),
            port: 25565,
        };
        let r = tcp_reason(&target, Duration::from_secs(600), &[], Some((&long, true)));
        let head = &r[..200];
        assert!(head.contains("without asking from now on"), "{head}");
        assert!(head.contains("for 10m: port 25565"), "{head}");

        let old = ShareSettings::default();
        let mut new = old.clone();
        new.approve_agent_shares = false;
        new.always_allow_spaces.push(long.clone());
        new.edge_consent.push(long.clone());
        let r = settings_reason(&old, &new).unwrap();
        let fixed = &r[..r.find(&long).unwrap()];
        assert!(fixed.contains("in every Space"), "{fixed}");
        assert!(fixed.contains("in the Spaces named here"), "{fixed}");
        assert!(fixed.contains("a paid server"), "{fixed}");
    }

    #[test]
    fn a_file_name_cannot_break_or_reorder_the_prompt() {
        let odd = Target::File {
            path: "/tmp/a\nb\u{202e}txt.key".into(),
        };
        let r = web_reason(&odd, Access::Public, None, None);
        assert!(r.ends_with("/tmp/a\\u{a}b\\u{202e}txt.key"), "{r}");
    }

    #[test]
    fn only_settings_that_let_more_agents_share_need_a_confirmation() {
        let strict = ShareSettings::default();
        let mut one = strict.clone();
        one.always_allow_spaces.push("local:mc".into());
        let mut all = strict.clone();
        all.approve_agent_shares = false;
        assert!(settings_reason(&strict, &all).unwrap().contains("every"));
        assert!(settings_reason(&strict, &one).unwrap().contains("local:mc"));
        // Kept as it was, or tightened.
        assert_eq!(settings_reason(&one, &one), None);
        assert_eq!(settings_reason(&one, &strict), None);
        assert_eq!(settings_reason(&all, &strict), None);
        let mut cap = strict.clone();
        cap.daily_cap_mib = 1;
        assert_eq!(settings_reason(&strict, &cap), None);
        // Both at once: neither hides the other.
        let mut both = all.clone();
        both.always_allow_spaces.push("local:mc".into());
        let r = settings_reason(&strict, &both).unwrap();
        assert!(r.contains("every") && r.contains("local:mc"), "{r}");
        // Spaces allowed for good outlast asking being turned on again.
        assert!(settings_reason(&all, &both).unwrap().contains("local:mc"));
    }

    #[test]
    fn agreeing_to_a_share_edge_needs_a_confirmation() {
        let old = ShareSettings::default();
        let mut new = old.clone();
        new.edge_consent.push("aws".into());
        let r = settings_reason(&old, &new).unwrap();
        assert!(r.contains("paid server") && r.contains("aws"), "{r}");
        assert_eq!(settings_reason(&new, &new), None);
        assert_eq!(settings_reason(&new, &old), None);
    }

    #[test]
    fn a_wider_allowlist_needs_a_confirmation_when_agents_share_unasked() {
        let allow = |list: &[&str], unasked: bool| ShareSettings {
            default_allow: list.iter().map(|s| s.to_string()).collect(),
            always_allow_spaces: unasked.then(|| "local:mc".into()).into_iter().collect(),
            ..Default::default()
        };
        let lan = allow(&["10.0.0.0/8"], true);
        let r = settings_reason(&lan, &allow(&[], true)).unwrap();
        assert!(r.contains("let anyone connect"), "{r}");
        let r = settings_reason(&lan, &allow(&["10.0.0.0/8", "203.0.113.7/32"], true)).unwrap();
        assert!(r.contains("203.0.113.7/32"), "{r}");
        // Narrower, or every agent share is asked about anyway.
        assert_eq!(settings_reason(&lan, &allow(&["10.1.0.0/16"], true)), None);
        assert_eq!(settings_reason(&allow(&[], true), &lan), None);
        assert_eq!(
            settings_reason(&allow(&["10.0.0.0/8"], false), &allow(&[], false)),
            None
        );
    }
}
