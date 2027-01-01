//! The tokens the gateway mints: the command router's bearer JWT
//! (`TaskGetCommandRouterAccess`, refreshed by the client when a call
//! answers `UNAUTHENTICATED`) and the auth token of `AuthTokenGet`
//! (`x-modal-auth-token`). HS256, keyed from the gateway's API key. The
//! client reads only `exp`.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};

type HmacSha256 = Hmac<Sha256>;

#[derive(Clone)]
pub struct Signer {
    key: [u8; 32],
}

fn now_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl Signer {
    /// A signer keyed from `secret` (the gateway's API key).
    pub fn new(secret: &str) -> Signer {
        let mut h = Sha256::new();
        h.update(b"cua-compat-modal-jwt\0");
        h.update(secret.as_bytes());
        Signer {
            key: h.finalize().into(),
        }
    }

    /// A token for `scope` (`"tcr"` or `"api"`) and `subject`, valid for `ttl_s`.
    pub fn mint(&self, scope: &str, subject: &str, ttl_s: u64) -> String {
        self.mint_with(scope, subject, ttl_s, serde_json::Value::Null)
    }

    /// [`Signer::mint`] with extra claims (an object). The `scope`, `subject`
    /// and `ttl_s` of the arguments always win: a collision in `extra`
    /// (`iss`, `scope`, `sub`, `iat`, `exp`) is dropped instead of silently
    /// shadowing the standard claim, so a caller cannot mint a token whose
    /// scope or expiry does not match what the named parameters asked for.
    pub fn mint_with(
        &self,
        scope: &str,
        subject: &str,
        ttl_s: u64,
        extra: serde_json::Value,
    ) -> String {
        let head = B64.encode(br#"{"alg":"HS256","typ":"JWT"}"#);
        let now = now_s();
        let mut claims = serde_json::Map::new();
        if let serde_json::Value::Object(e) = extra {
            for (k, v) in e {
                claims.insert(k, v);
            }
        }
        claims.insert("iss".into(), json!("cua-compat-modal"));
        claims.insert("scope".into(), json!(scope));
        claims.insert("sub".into(), json!(subject));
        claims.insert("iat".into(), json!(now));
        claims.insert("exp".into(), json!(now + ttl_s));
        let body = B64.encode(serde_json::Value::Object(claims).to_string());
        let sig = self.sign(&format!("{head}.{body}"));
        format!("{head}.{body}.{sig}")
    }

    fn sign(&self, data: &str) -> String {
        let mut mac = HmacSha256::new_from_slice(&self.key).expect("hmac key");
        mac.update(data.as_bytes());
        B64.encode(mac.finalize().into_bytes())
    }

    /// The claims of a valid, unexpired token of `scope`.
    pub fn verify(&self, token: &str, scope: &str) -> Result<Value, &'static str> {
        let mut parts = token.split('.');
        let (Some(h), Some(b), Some(s), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err("malformed token");
        };
        let mut mac = HmacSha256::new_from_slice(&self.key).expect("hmac key");
        mac.update(format!("{h}.{b}").as_bytes());
        let sig = B64.decode(s).map_err(|_| "malformed token")?;
        mac.verify_slice(&sig)
            .map_err(|_| "invalid token signature")?;
        let claims: Value = serde_json::from_slice(&B64.decode(b).map_err(|_| "malformed token")?)
            .map_err(|_| "malformed token")?;
        if claims["scope"] != scope {
            return Err("token has the wrong scope");
        }
        if claims["exp"].as_u64().unwrap_or(0) <= now_s() {
            return Err("token expired");
        }
        Ok(claims)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_verify_and_expire() {
        let s = Signer::new("k");
        let t = s.mint("tcr", "ta-1", 60);
        let c = s.verify(&t, "tcr").unwrap();
        assert_eq!(c["sub"], "ta-1");
        assert!(s.verify(&t, "api").is_err());
        assert!(Signer::new("other").verify(&t, "tcr").is_err());
        let mut bad = t.clone();
        bad.push('x');
        assert!(s.verify(&bad, "tcr").is_err());
        assert_eq!(
            s.verify(&s.mint("tcr", "x", 0), "tcr"),
            Err("token expired")
        );
    }

    #[test]
    fn extra_claims_cannot_shadow_standard_ones() {
        let s = Signer::new("k");
        // Extras that name the standard claims must not override the
        // arguments: a minted token must verify under the real scope, carry
        // the real subject, and outlive a bogus `exp` the extras tried to
        // inject.
        let extra = serde_json::json!({
            "iss": "impostor",
            "scope": "api",
            "sub": "ta-evil",
            "iat": 1u64,
            "exp": 1u64,
            "kid": "k-1",
        });
        let t = s.mint_with("tcr", "ta-1", 3600, extra);
        let c = s.verify(&t, "tcr").expect("standard scope verifies");
        assert!(
            s.verify(&t, "api").is_err(),
            "extras must not move the token to the `api` scope"
        );
        assert_eq!(c["scope"], "tcr");
        assert_eq!(c["sub"], "ta-1");
        assert_eq!(c["iss"], "cua-compat-modal");
        assert!(
            c["exp"].as_u64().unwrap() > now_s() + 3500,
            "standard exp (ttl_s away) must win over the extras' exp=1"
        );
        assert!(c["iat"].as_u64().unwrap() >= now_s() - 5);
        // Non-colliding extras still flow through.
        assert_eq!(c["kid"], "k-1");
    }

    #[test]
    fn a_non_object_extra_leaves_only_the_standard_claims() {
        let s = Signer::new("k");
        let t = s.mint_with("api", "u-1", 60, serde_json::Value::Null);
        let c = s.verify(&t, "api").unwrap();
        assert_eq!(c["sub"], "u-1");
        assert_eq!(c["scope"], "api");
        assert_eq!(c.as_object().unwrap().len(), 5);
    }
}
