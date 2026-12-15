//! The signed values the connector's OAuth server hands out: client ids,
//! client secrets, authorization codes, access and refresh tokens.
//!
//! Each is `mcp1.<payload>.<mac>`: the payload is base64url JSON naming its
//! kind (`typ`), and the MAC is HMAC-SHA256 over `mcp1.<payload>` under a key
//! derived from `SECRET` for this use alone, so a session cookie's signature
//! can never be replayed as one of these or the other way round. A value of
//! one kind is never accepted as another.

use base64::Engine;
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::{env, js};

const PREFIX: &str = "mcp1";
const KEY_INFO: &[u8] = b"mail mcp oauth signing key v1";
const CLIENT_SECRET_INFO: &str = "client-secret:";

/// How long each kind holds, in seconds.
pub const CODE_LIFETIME: i64 = 5 * 60;
pub const ACCESS_LIFETIME: i64 = 60 * 60;
/// How long a grant lasts from the user's consent, refreshes included.
pub const REFRESH_LIFETIME: i64 = 30 * 24 * 60 * 60;

/// The longest value [`Signer::open`] reads; anything longer is not ours.
pub const MAX_TOKEN_LENGTH: usize = 8 * 1024;

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// The current time in seconds.
pub fn now() -> i64 {
    js::now_ms() / 1000
}

/// A digest of a client id short enough to carry in every code and token.
pub fn client_digest(client_id: &str) -> String {
    b64(&Sha256::digest(client_id.as_bytes())[..16])
}

/// A registered client. Its id is this, signed: registration stores nothing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Client {
    pub typ: String,
    pub name: String,
    pub redirect_uris: Vec<String>,
    /// `none` for a public client, or how a confidential one presents its secret.
    pub auth: String,
    pub iat: i64,
    /// A random id, so every registration is a client of its own.
    pub jti: String,
}

/// What a granted authorization code carries to the token endpoint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Code {
    pub typ: String,
    pub sub: String,
    /// The account's credential generation when the user consented.
    pub pv: i64,
    /// [`client_digest`] of the client the code was issued to.
    pub cid: String,
    pub redirect_uri: String,
    /// The PKCE S256 challenge.
    pub challenge: String,
    pub scope: String,
    pub exp: i64,
    /// A random id, so a code can be refused the second time it is redeemed.
    pub jti: String,
    /// When the user consented: the grant ends [`REFRESH_LIFETIME`] after it.
    pub auth_time: i64,
    /// How the user proved who they were, [`VIA_PASSWORD`] or [`VIA_SSO`].
    pub via: String,
    /// The row a [`VIA_SSO`] grant keeps its provider sign-in in (`grants`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gid: Option<String>,
    /// The authorization request named `redirect_uri`, so redeeming the code
    /// must name it too (RFC 6749 §4.1.3).
    #[serde(default)]
    pub redirect_given: bool,
}

/// An access or refresh token.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Grant {
    pub typ: String,
    pub sub: String,
    pub pv: i64,
    pub cid: String,
    /// The resource (the MCP endpoint's URL) the grant is for.
    pub aud: String,
    pub scope: String,
    pub exp: i64,
    /// When the user consented. Copied, never renewed, on every refresh.
    pub auth_time: i64,
    /// How the user proved who they were, [`VIA_PASSWORD`] or [`VIA_SSO`].
    pub via: String,
    /// The row a [`VIA_SSO`] grant keeps its provider sign-in in (`grants`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gid: Option<String>,
}

/// A consent the user gave, waiting on the provider sign-in made for it:
/// what the code will carry once that sign-in comes back. It travels in a
/// cookie of the browser that gave it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pending {
    pub typ: String,
    /// [`client_digest`] of the client the user allowed.
    pub cid: String,
    pub client_name: String,
    pub redirect_uri: String,
    pub challenge: String,
    pub state: Option<String>,
    pub redirect_given: bool,
    /// The `state` of the provider sign-in started for this consent: only
    /// that sign-in's callback finishes it.
    pub login_state: String,
    pub exp: i64,
    /// The access the user picked (`scopes::Access::scope`). A consent
    /// waiting since before sending existed carries none, and reads.
    #[serde(default = "read_scope")]
    pub scope: String,
}

fn read_scope() -> String {
    super::scopes::READ.to_string()
}

/// The user signed in with their password, on the consent page or in the
/// session it found.
pub const VIA_PASSWORD: &str = "password";
/// The user signed in at the provider, in a sign-in made for this grant.
pub const VIA_SSO: &str = "sso";

pub const TYP_CLIENT: &str = "client";
pub const TYP_CODE: &str = "code";
pub const TYP_ACCESS: &str = "access";
pub const TYP_REFRESH: &str = "refresh";
pub const TYP_PENDING: &str = "pending";

/// Signs and opens the values, under a key derived from a secret.
pub struct Signer {
    key: [u8; 32],
}

impl Signer {
    pub fn from_secret(secret: &str) -> Signer {
        let mut key = [0u8; 32];
        Hkdf::<Sha256>::new(None, secret.as_bytes())
            .expand(KEY_INFO, &mut key)
            .expect("32 bytes is a valid HKDF-SHA256 output length");
        Signer { key }
    }

    /// The signer for the running server, from `SECRET`, which the server
    /// refuses to boot without.
    pub fn current() -> Signer {
        Signer::from_secret(&env::var("SECRET").unwrap_or_default())
    }

    fn mac(&self, message: &str) -> Vec<u8> {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.key).expect("HMAC takes a key of any length");
        mac.update(message.as_bytes());
        mac.finalize().into_bytes().to_vec()
    }

    pub fn seal<T: Serialize>(&self, claims: &T) -> String {
        let payload = b64(&serde_json::to_vec(claims).expect("the claims serialize"));
        let signed = format!("{PREFIX}.{payload}");
        let mac = b64(&self.mac(&signed));
        format!("{signed}.{mac}")
    }

    /// The claims of a value this signer sealed with kind `typ`, or `None`
    /// for anything else: a bad signature, another kind, or an expired one
    /// (when the kind has an `exp`).
    pub fn open<T: DeserializeOwned>(&self, value: &str, typ: &str) -> Option<T> {
        if value.len() > MAX_TOKEN_LENGTH {
            return None;
        }
        let (signed, mac) = value.rsplit_once('.')?;
        let payload = signed.strip_prefix(PREFIX)?.strip_prefix('.')?;
        let given = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(mac).ok()?;
        if !bool::from(self.mac(signed).ct_eq(&given)) {
            return None;
        }
        let json: serde_json::Value =
            serde_json::from_slice(&base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload).ok()?).ok()?;
        if json.get("typ").and_then(serde_json::Value::as_str) != Some(typ) {
            return None;
        }
        if let Some(exp) = json.get("exp") {
            if exp.as_i64().is_none_or(|exp| exp <= now()) {
                return None;
            }
        }
        serde_json::from_value(json).ok()
    }

    /// The secret of a confidential client, derived from its id.
    pub fn client_secret(&self, client_id: &str) -> String {
        b64(&self.mac(&format!("{CLIENT_SECRET_INFO}{client_id}")))
    }

    pub fn is_client_secret(&self, client_id: &str, secret: &str) -> bool {
        bool::from(self.client_secret(client_id).as_bytes().ct_eq(secret.as_bytes()))
    }
}

/// `BASE64URL(SHA256(verifier))`, the S256 challenge of a PKCE verifier.
pub fn s256_challenge(verifier: &str) -> String {
    b64(&Sha256::digest(verifier.as_bytes()))
}

/// Whether a PKCE verifier is well formed (RFC 7636 §4.1): 43 to 128 of the
/// unreserved characters.
pub fn is_valid_verifier(verifier: &str) -> bool {
    (43..=128).contains(&verifier.len())
        && verifier.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
}

/// A random id for a code.
pub fn random_id() -> String {
    b64(&rand::random::<[u8; 16]>())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_consent_pending_since_before_sending_reads() {
        let old = serde_json::json!({
            "typ": "pending", "cid": "c", "client_name": "Claude", "redirect_uri": "https://claude.ai/cb",
            "challenge": "x", "state": null, "redirect_given": true, "login_state": "s", "exp": 1,
        });
        let pending: Pending = serde_json::from_value(old).unwrap();
        assert_eq!(pending.scope, "mail.read");
    }

    fn grant(typ: &str, exp: i64) -> Grant {
        Grant {
            typ: typ.into(),
            sub: "user-1".into(),
            pv: 2,
            cid: client_digest("client"),
            aud: "https://mail.test/mcp".into(),
            scope: "mail.read".into(),
            exp,
            auth_time: now(),
            via: VIA_PASSWORD.into(),
            gid: None,
        }
    }

    #[test]
    fn a_sealed_value_opens_as_its_own_kind_only() {
        let signer = Signer::from_secret("TEST_SECRET_DO_NOT_USE");
        let access = grant(TYP_ACCESS, now() + 60);
        let sealed = signer.seal(&access);
        assert!(sealed.starts_with("mcp1."));
        assert_eq!(signer.open::<Grant>(&sealed, TYP_ACCESS), Some(access));
        assert_eq!(signer.open::<Grant>(&sealed, TYP_REFRESH), None);
        assert_eq!(signer.open::<Grant>(&sealed, TYP_CODE), None);
    }

    #[test]
    fn a_value_signed_under_another_secret_or_altered_is_refused() {
        let signer = Signer::from_secret("TEST_SECRET_DO_NOT_USE");
        let other = Signer::from_secret("OTHER_TEST_SECRET");
        let sealed = other.seal(&grant(TYP_ACCESS, now() + 60));
        assert_eq!(signer.open::<Grant>(&sealed, TYP_ACCESS), None);

        let sealed = signer.seal(&grant(TYP_ACCESS, now() + 60));
        let (head, mac) = sealed.rsplit_once('.').unwrap();
        let forged_payload = b64(&serde_json::to_vec(&grant(TYP_ACCESS, now() + 999_999)).unwrap());
        assert_eq!(signer.open::<Grant>(&format!("mcp1.{forged_payload}.{mac}"), TYP_ACCESS), None);
        assert_eq!(signer.open::<Grant>(&format!("{head}.{mac}x"), TYP_ACCESS), None);
        assert_eq!(signer.open::<Grant>("", TYP_ACCESS), None);
        assert_eq!(signer.open::<Grant>("mcp1..", TYP_ACCESS), None);
        assert_eq!(signer.open::<Grant>(&"a".repeat(MAX_TOKEN_LENGTH + 1), TYP_ACCESS), None);
    }

    #[test]
    fn an_expired_value_is_refused() {
        let signer = Signer::from_secret("TEST_SECRET_DO_NOT_USE");
        assert_eq!(signer.open::<Grant>(&signer.seal(&grant(TYP_ACCESS, now() - 1)), TYP_ACCESS), None);
        assert_eq!(signer.open::<Grant>(&signer.seal(&grant(TYP_ACCESS, now())), TYP_ACCESS), None);
    }

    #[test]
    fn the_session_cookie_key_is_not_the_token_key() {
        // A value signed the way the session cookie is, with SECRET itself as
        // the HMAC key, never opens.
        let secret = "TEST_SECRET_DO_NOT_USE";
        let payload = format!("mcp1.{}", b64(&serde_json::to_vec(&grant(TYP_ACCESS, now() + 60)).unwrap()));
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(payload.as_bytes());
        let forged = format!("{payload}.{}", b64(&mac.finalize().into_bytes()));
        assert_eq!(Signer::from_secret(secret).open::<Grant>(&forged, TYP_ACCESS), None);
    }

    #[test]
    fn client_secrets_are_bound_to_their_client() {
        let signer = Signer::from_secret("TEST_SECRET_DO_NOT_USE");
        let secret = signer.client_secret("client-a");
        assert!(signer.is_client_secret("client-a", &secret));
        assert!(!signer.is_client_secret("client-b", &secret));
        assert!(!signer.is_client_secret("client-a", ""));
    }

    #[test]
    fn pkce_s256() {
        // RFC 7636 appendix B.
        assert_eq!(s256_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        assert!(is_valid_verifier("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"));
        assert!(!is_valid_verifier("short"));
        assert!(!is_valid_verifier(&"a".repeat(129)));
        assert!(!is_valid_verifier(&format!("{}+", "a".repeat(43))));
    }
}
