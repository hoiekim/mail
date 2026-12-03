//! The key that signs session cookies.

use anyhow::{bail, Result};
use serde_json::json;

use crate::{env, logger};

/// Values this repository publishes; signing with one grants no integrity.
/// `"secret"` is the key a boot without `SECRET` once fell back to.
const PUBLISHED_VALUES: [&str; 2] = ["secret", "inbox"];

const RECOMMENDED_LENGTH: usize = 32;

const GENERATE: &str = "generate one with `openssl rand -base64 32`";

/// Resolves the signing key. The server refuses to boot on a missing or
/// publicly known key, and warns about a short one.
pub fn resolve_session_secret() -> Result<String> {
    let secret = env::var("SECRET").unwrap_or_default();
    let value = crate::js::trim(&secret);

    if value.is_empty() {
        bail!(
            "SECRET is not set. It signs session cookies, so without a private value anyone could forge one. Set SECRET in the deployment environment ({GENERATE})."
        );
    }

    if PUBLISHED_VALUES.contains(&value) {
        bail!(
            "SECRET is set to a value published in this repository, so every session cookie is forgeable. Set a private SECRET in the deployment environment ({GENERATE})."
        );
    }

    if crate::js::utf16_len(value) < RECOMMENDED_LENGTH {
        logger::warn(
            format!(
                "[CONFIG WARNING] SECRET is shorter than the recommended {RECOMMENDED_LENGTH} characters, which\n  weakens the session cookie signature against an offline search — {GENERATE}."
            ),
            json!({ "length": crate::js::utf16_len(value) }),
        );
    }

    // The untrimmed value: trimming would change the signing key of a
    // deployment whose secret has surrounding whitespace.
    Ok(secret.clone())
}
