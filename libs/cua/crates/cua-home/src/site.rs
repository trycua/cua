//! Which site a host belongs to: the grouping the Keyvault broker, the
//! browser readers of a teleport and the app core all use, in one place so
//! they can never disagree.
//!
//! This is not a full Public Suffix List. It knows the shapes of a suffix
//! many owners share (`com.mx`, `github.io`, `s3.eu-west-1.amazonaws.com`)
//! and otherwise takes the last two labels. Where the list is unsure it
//! splits: one site too many asks a person twice, one too few hands an
//! owner's sign-in to their neighbours.

/// Second-level labels a country registry sells names under (`co.kr`,
/// `com.mx`, `gob.ar`).
const REGISTRY_LABELS: &[&str] = &[
    "ac", "co", "com", "edu", "go", "gob", "gouv", "gov", "gub", "gv", "k12", "mil", "ne", "net",
    "nom", "or", "org", "sch",
];

/// Registry suffixes whose second label is an ordinary name elsewhere
/// (`id.me`), by top-level domain.
#[rustfmt::skip]
const REGISTRY_DOMAINS: &[(&str, &[&str])] = &[
    ("at", &["priv"]),
    ("au", &["asn", "id"]),
    ("br", &[
        "adm", "adv", "agr", "app", "arq", "art", "blog", "coop", "dev", "ecn", "eco", "emp",
        "eng", "esp", "etc", "far", "flog", "fot", "ind", "inf", "jor", "jus", "leg", "log", "med",
        "mus", "not", "odo", "ong", "pro", "psc", "psi", "rec", "seg", "srv", "tec", "tur", "tv",
        "vet", "vlog", "wiki",
    ]),
    ("ca", &["ab", "bc", "gc", "mb", "nb", "nf", "nl", "ns", "nt", "nu", "on", "pe", "qc", "sk", "yk"]),
    ("cn", &[
        "ah", "bj", "cq", "fj", "gd", "gs", "gx", "gz", "ha", "hb", "he", "hi", "hk", "hl", "hn",
        "jl", "js", "jx", "ln", "mo", "nm", "nx", "qh", "sc", "sd", "sh", "sn", "sx", "tj", "tw",
        "xj", "xz", "yn", "zj",
    ]),
    ("com", &["br", "cn", "co", "de", "eu", "gr", "jpn", "mex", "ru", "sa", "uk", "us", "za"]),
    ("fr", &["asso", "prd", "tm"]),
    ("hk", &["idv"]),
    ("id", &["biz", "desa", "my", "ponpes", "web"]),
    ("il", &["idf", "muni"]),
    ("in", &["firm", "gen", "ind", "nic", "res"]),
    ("jp", &["ad", "ed", "gr", "lg"]),
    ("ke", &["info", "me", "mobi", "sc"]),
    ("kr", &["es", "hs", "kg", "ms", "pe", "re", "sc"]),
    ("net", &["gb", "hu", "in", "jp", "se", "uk"]),
    ("nz", &["cri", "geek", "gen", "govt", "health", "iwi", "kiwi", "maori", "parliament", "school"]),
    ("org", &["ae", "eu", "us", "za"]),
    ("pl", &["biz", "info", "waw"]),
    ("sg", &["per"]),
    ("th", &["in", "mi"]),
    ("tr", &["av", "bbs", "bel", "biz", "dr", "gen", "info", "kep", "name", "pol", "tel", "tsk", "tv", "web"]),
    ("tw", &["club", "ebiz", "game", "idv"]),
    ("uk", &["ltd", "me", "nhs", "plc", "police"]),
    ("us", &[
        "ak", "al", "ar", "as", "az", "ca", "co", "ct", "dc", "de", "dni", "fl", "ga", "gu", "hi",
        "ia", "id", "il", "in", "isa", "ks", "ky", "la", "ma", "md", "me", "mi", "mn", "mo", "ms",
        "mt", "nc", "nd", "ne", "nh", "nj", "nm", "nsn", "nv", "ny", "oh", "ok", "or", "pa", "pr",
        "ri", "sc", "sd", "tn", "tx", "ut", "va", "vi", "vt", "wa", "wi", "wv", "wy",
    ]),
    ("ve", &["info", "web"]),
    ("vn", &["biz", "health", "info", "name", "pro"]),
    ("za", &["law", "school", "web"]),
];

/// Domains whose owner hands subdomains to unrelated people, and registries
/// that sell names two levels down. A label ending in `*` matches any label
/// that starts so. A leading `*` (a region, a cluster) also covers the
/// domain without it, where some hosts have none.
#[rustfmt::skip]
const SHARED_HOSTS: &[&str] = &[
    // Registries.
    "*.bd", "*.ck", "*.er", "*.fk", "*.jm", "*.kh", "*.mm", "*.np", "*.pg",
    "cc.*.us", "k12.*.us", "lib.*.us",
    // Amazon Web Services (`amazonaws.com.cn` is read as `amazonaws.com`).
    "*.compute.amazonaws.com", "*.elb.amazonaws.com", "*.es.amazonaws.com",
    "compute-1.amazonaws.com", "execute-api.*.amazonaws.com",
    "s3.amazonaws.com", "s3-*.amazonaws.com", "s3.*.amazonaws.com", "s3-*.*.amazonaws.com",
    "s3.dualstack.*.amazonaws.com", "s3-*.dualstack.*.amazonaws.com",
    "*.awsapprunner.com", "*.elasticbeanstalk.com", "amplifyapp.com",
    "auth.*.amazoncognito.com", "awsapps.com", "cloudfront.net", "lambda-url.*.on.aws",
    "transfer-webapp.*.on.aws",
    // Microsoft Azure.
    "*.azurecontainer.io", "*.azurecontainerapps.io", "*.azurestaticapps.net",
    "*.azurewebsites.net", "*.blob.core.windows.net", "*.cloudapp.azure.com",
    "*.web.core.windows.net", "azure-api.net", "azureedge.net", "azurefd.net", "cloudapp.net",
    "file.core.windows.net", "servicebus.windows.net", "trafficmanager.net",
    // Google.
    "*.cloudshell.dev", "*.r.appspot.com", "*.run.app", "appspot.com", "blogspot.com",
    "cloudfunctions.net", "firebaseapp.com", "translate.goog", "usercontent.goog", "web.app",
    // Other clouds.
    "*.digitaloceanspaces.com", "*.linodeobjects.com", "*.oraclecloudapps.com",
    "*.vultrobjects.com", "b-cdn.net", "edgecompute.app", "freetls.fastly.net",
    "global.ssl.fastly.net", "ip.linodeusercontent.com", "ondigitalocean.app",
    // Cloudflare.
    "cfargotunnel.com", "cloudflareaccess.com", "pages.dev", "r2.dev", "trycloudflare.com",
    "workers.dev",
    // App and page hosts.
    "*.code.run", "*.databricksapps.com", "*.replit.dev", "bitbucket.io", "bolt.host",
    "bubbleapps.io", "carrd.co", "codeberg.page", "csb.app", "preview.csb.app", "deno.dev",
    "deno.net", "e2b.app", "easypanel.host", "editorx.io", "expo.app", "fly.dev", "framer.app",
    "framer.media", "framer.website", "framercanvas.com", "ghost.io", "gitbook.io", "github.io",
    "githubusercontent.com", "gitlab.io", "glide.page", "glitch.me", "gradio.live",
    "herokuapp.com", "hf.space", "static.hf.space", "id.repl.co", "jimdosite.com", "koyeb.app",
    "lovable.app", "lovableproject.com", "modal.host", "modal.run", "myshopify.com",
    "mystrikingly.com", "neocities.org", "netlify.app", "northflank.app", "notion.site",
    "now.sh", "observablehq.cloud", "onrender.com", "pythonanywhere.com",
    "eu.pythonanywhere.com", "readthedocs.io", "repl.co", "repl.run", "replit.app",
    "shinyapps.io", "shopifypreview.com", "softr.app", "streamlit.app", "streamlitapp.com",
    "supabase.co", "supabase.in", "supabase.net", "surge.sh", "tilda.ws", "up.railway.app",
    "vercel.app", "vercel.dev", "webcontainer.io", "webflow.io", "weebly.com", "weeblysite.com",
    "wixsite.com", "wixstudio.com", "wordpress.com", "zeabur.app",
    // Development machines and tunnels.
    "*.app.github.dev", "github.dev", "githubpreview.dev", "*.gitpod.io", "*.devtunnels.ms",
    "lhr.life", "loca.lt", "localhost.run", "localtunnel.me", "ngrok-free.app", "ngrok-free.dev",
    "ngrok.app", "ngrok.dev", "ngrok.io", "ap.ngrok.io", "au.ngrok.io", "eu.ngrok.io",
    "in.ngrok.io", "jp.ngrok.io", "sa.ngrok.io", "us.ngrok.io", "serveo.net", "tunnelmole.net",
    // Dynamic DNS.
    "chickenkiller.com", "ddns.net", "duckdns.org", "dyndns.org", "dynu.net", "freeddns.org",
    "hopto.org", "mooo.com", "myqnapcloud.com", "no-ip.org", "synology.me", "sytes.net",
    "zapto.org",
];

/// Whether `domain` is `pattern` (see [`SHARED_HOSTS`]).
fn is_shared_host(domain: &str, pattern: &str) -> bool {
    if pattern.strip_prefix("*.") == Some(domain) {
        return true;
    }
    let (mut labels, mut wanted) = (domain.split('.'), pattern.split('.'));
    loop {
        match (labels.next(), wanted.next()) {
            (None, None) => return true,
            (Some(l), Some(w)) => match w.strip_suffix('*') {
                Some(start) if l.starts_with(start) => {}
                None if l == w => {}
                _ => return false,
            },
            _ => return false,
        }
    }
}

/// Whether unrelated owners hold names directly under `domain` (a lower-case
/// host): a top-level domain, a registry's second level or a shared host.
pub fn is_public_suffix(domain: &str) -> bool {
    let Some((second, tld)) = domain.split_once('.') else {
        return true;
    };
    let country = tld.len() == 2 && tld.bytes().all(|b| b.is_ascii_alphabetic());
    // Amazon's China regions have the same hosts under one more label.
    let host = match domain.strip_suffix(".cn") {
        Some(d) if d.ends_with(".amazonaws.com") => d,
        _ => domain,
    };
    country && REGISTRY_LABELS.contains(&second)
        || REGISTRY_DOMAINS
            .iter()
            .any(|(t, seconds)| *t == tld && seconds.contains(&second))
        || SHARED_HOSTS.iter().any(|p| is_shared_host(host, p))
}

/// The host of a cookie domain, an origin or a host: scheme, credentials,
/// port and path are dropped, leading and trailing dots too, and it is
/// lower-cased (`https://App.GitHub.com:8443/x` and `.app.github.com` are
/// `app.github.com`; `http://[::1]:80` is `::1`). A backslash ends the host,
/// as it does in a browser.
pub fn host_of(domain: &str) -> String {
    let d = domain.trim();
    let d = match d.split_once("://") {
        Some((scheme, rest))
            if scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')) =>
        {
            rest
        }
        _ => d,
    };
    let d = d.split(['/', '\\', '?', '#']).next().unwrap_or(d);
    let d = d.rsplit_once('@').map_or(d, |(_, r)| r);
    if let Some((v6, _)) = d.strip_prefix('[').and_then(|r| r.split_once(']')) {
        return v6.to_ascii_lowercase();
    }
    let d = match d.rsplit_once(':') {
        Some((h, port)) if port.bytes().all(|c| c.is_ascii_digit()) && !h.contains(':') => h,
        _ => d,
    };
    d.trim_matches('.').to_ascii_lowercase()
}

/// `scheme://host[:port]` of an http(s) URL, lower-cased, default port
/// dropped; `None` otherwise, and for a URL with whitespace or control
/// characters in its origin, which browsers do not agree on.
pub fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.trim().split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    // A browser ends the host at a backslash too: in
    // `https://evil.example\@github.com` it is `evil.example`.
    let authority = rest.split(['/', '\\', '?', '#']).next()?;
    let authority = authority.rsplit('@').next()?.to_ascii_lowercase();
    if authority.is_empty() || authority.contains(|c: char| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let default_port = if scheme == "https" { ":443" } else { ":80" };
    let authority = authority.strip_suffix(default_port).unwrap_or(&authority);
    Some(format!("{scheme}://{authority}"))
}

/// Whether `host` is an IP address: it has no parent domain.
fn is_address(host: &str) -> bool {
    host.contains(':') || host.bytes().all(|b| b.is_ascii_digit() || b == b'.')
}

/// Whether `host` (or a site name) is `site` or a subdomain of it. A suffix
/// many owners share (`com`, `github.io`) is only itself: a request for it
/// must not cover everyone under it. Both are names, not URLs: a caller that
/// has a cookie domain or an origin takes its [`host_of`] first.
pub fn host_in_site(host: &str, site: &str) -> bool {
    let (h, s) = (
        host.trim().to_ascii_lowercase(),
        site.trim().to_ascii_lowercase(),
    );
    !s.is_empty()
        && (h == s
            || !is_address(&h)
                && !is_public_suffix(&s)
                && h.strip_suffix(&s).is_some_and(|sub| sub.ends_with('.')))
}

/// A conservative registrable domain for a cookie host, an origin or a host:
/// the shortest parent of [`host_of`] that is not a shared suffix
/// (`www.shop.com.mx` is `shop.com.mx`, `alice.github.io` is itself). A bare
/// suffix and an IP address are their own site.
pub fn site_of(domain: &str) -> String {
    let host = host_of(domain);
    if is_address(&host) {
        return host;
    }
    let mut site = host.as_str();
    while !is_public_suffix(site)
        && let Some((_, parent)) = site.split_once('.')
        && !is_public_suffix(parent)
    {
        site = parent;
    }
    site.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unrelated_owners_under_a_shared_suffix_are_separate_sites() {
        for (host, site) in [
            (".github.com", "github.com"),
            ("https://gist.github.com:8443/x", "github.com"),
            ("www.bbc.co.uk", "bbc.co.uk"),
            ("www.bank.com.mx", "bank.com.mx"),
            ("shop.com.sg", "shop.com.sg"),
            ("a.b.example.co.kr", "example.co.kr"),
            ("dept.gob.ar", "dept.gob.ar"),
            ("x.alice.github.io", "alice.github.io"),
            ("app-1.vercel.app", "app-1.vercel.app"),
            ("svc-uc.a.run.app", "svc-uc.a.run.app"),
            ("api.t.co", "t.co"),
            ("api.id.me", "id.me"),
            ("www.example.de", "example.de"),
            ("alice.k12.ca.us", "alice.k12.ca.us"),
            // A state's names belong to its cities, counties and agencies.
            ("www.courts.ca.us", "courts.ca.us"),
            ("www.dmv.ny.us", "dmv.ny.us"),
            ("tx.us", "tx.us"),
            ("www.example.us", "example.us"),
            ("www.shop.art.br", "shop.art.br"),
            ("www.shop.uk.com", "shop.uk.com"),
            ("www.shop.com.bd", "shop.com.bd"),
            // A bare suffix is itself, never its parent.
            ("com.mx", "com.mx"),
            ("github.io", "github.io"),
            ("a.run.app", "a.run.app"),
            ("localhost", "localhost"),
            ("http://127.0.0.1:8000", "127.0.0.1"),
            ("http://[::1]:8000", "::1"),
            ("api.github.com.", "github.com"),
            ("", ""),
        ] {
            assert_eq!(site_of(host), site, "{host}");
        }
    }

    /// Two customers of one hosting provider, and each with a page below its
    /// own host: never one site, wherever the provider puts the region.
    #[test]
    fn customers_of_one_host_are_separate_sites() {
        for suffix in [
            "s3.us-west-2.amazonaws.com",
            "s3-us-west-2.amazonaws.com",
            "s3-website-us-east-1.amazonaws.com",
            "s3-website.eu-central-1.amazonaws.com",
            "s3.dualstack.eu-west-1.amazonaws.com",
            "s3.cn-north-1.amazonaws.com.cn",
            "execute-api.us-east-1.amazonaws.com",
            "us-east-1.elb.amazonaws.com",
            "us-west-2.compute.amazonaws.com",
            "lambda-url.us-east-1.on.aws",
            "auth.us-east-1.amazoncognito.com",
            "us-east-1.awsapprunner.com",
            "us-east-1.elasticbeanstalk.com",
            "europe-west1.run.app",
            "uc.r.appspot.com",
            "westeurope.azurecontainerapps.io",
            "2.azurestaticapps.net",
            "canadacentral-01.azurewebsites.net",
            "westus2.cloudapp.azure.com",
            "z13.web.core.windows.net",
            "blob.core.windows.net",
            "nyc3.digitaloceanspaces.com",
            "r2.dev",
            "replit.app",
            "hf.space",
            "wordpress.com",
            "wixsite.com",
            "duckdns.org",
            "supabase.co",
            "amplifyapp.com",
            "eu.ngrok.io",
            "up.railway.app",
        ] {
            assert!(is_public_suffix(suffix), "{suffix}");
            assert_eq!(site_of(suffix), suffix);
            let (a, b) = (format!("alice.{suffix}"), format!("bob.{suffix}"));
            assert_eq!(site_of(&a), a);
            assert!(site_of(&format!("www.{a}")).contains("alice"));
            assert_ne!(site_of(&a), site_of(&b));
        }
    }

    /// A provider's own hosts stay one site.
    #[test]
    fn ordinary_hosts_keep_their_site() {
        for (host, site) in [
            ("console.aws.amazon.com", "amazon.com"),
            ("sts.us-east-1.amazonaws.com", "amazonaws.com"),
            ("portal.azure.com", "azure.com"),
            ("login.live.com", "live.com"),
            ("mail.google.com", "google.com"),
            ("app.supabase.com", "supabase.com"),
            ("dashboard.ngrok.com", "ngrok.com"),
            ("api.web.de", "web.de"),
            ("www.info.fr", "info.fr"),
        ] {
            assert_eq!(site_of(host), site, "{host}");
        }
    }

    #[test]
    fn a_site_covers_its_subdomains_and_nothing_else() {
        assert!(host_in_site("api.GitHub.com", "github.com"));
        assert!(host_in_site("github.io", "github.io"));
        for (host, site) in [
            ("evilgithub.com", "github.com"),
            ("alice.github.io", "github.io"),
            ("127.0.0.1", "0.1"),
            ("github.com", ""),
            ("courts.ca.us", "ca.us"),
        ] {
            assert!(!host_in_site(host, site), "{host} in {site}");
        }
    }

    #[test]
    fn the_host_is_the_one_a_browser_would_open() {
        for (url, host) in [
            (r"https://evil.example\@github.com/", "evil.example"),
            ("https://user:pw@github.com/", "github.com"),
            ("evil.example/?next=https://github.com", "evil.example"),
            ("https://[2001:DB8::1]:8443/x", "2001:db8::1"),
            ("GitHub.com.:443", "github.com"),
        ] {
            assert_eq!(host_of(url), host, "{url}");
        }
    }
}
