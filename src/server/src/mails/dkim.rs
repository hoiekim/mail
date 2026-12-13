//! DKIM signatures (RFC 6376) for mail this server delivers itself:
//! `rsa-sha256`, with relaxed canonicalization of both headers and body.

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use rsa::pkcs1::DecodeRsaPrivateKey;
use rsa::pkcs1v15::SigningKey;
use rsa::pkcs8::{DecodePrivateKey, EncodePublicKey};
use rsa::sha2::{Digest, Sha256};
use rsa::signature::{SignatureEncoding, Signer};
use rsa::traits::PublicKeyParts;
use rsa::RsaPrivateKey;

use crate::env;

/// Mail servers ignore DKIM keys shorter than this (RFC 8301).
const MIN_KEY_BITS: usize = 1024;

/// The headers signed, when the message has them. Leaving out the ones a
/// relay may add or rewrite keeps the signature valid on the way.
const SIGNED_HEADERS: [&str; 10] = [
    "From",
    "To",
    "Cc",
    "Subject",
    "Date",
    "Message-ID",
    "In-Reply-To",
    "References",
    "MIME-Version",
    "Content-Type",
];

/// A DKIM private key and the selector its public key is published under:
/// `<selector>._domainkey.<domain>`.
pub struct DkimKey {
    selector: String,
    key: RsaPrivateKey,
}

impl std::fmt::Debug for DkimKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DkimKey").field("selector", &self.selector).finish_non_exhaustive()
    }
}

/// A selector is one or more DNS labels.
fn is_selector(selector: &str) -> bool {
    !selector.is_empty()
        && selector.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                && !label.starts_with('-')
                && !label.ends_with('-')
        })
}

impl DkimKey {
    /// `DKIM_SELECTOR` and `DKIM_PRIVATE_KEY`: `None` when either is unset
    /// or empty, an error when they are set but can't be used.
    pub fn from_env() -> Result<Option<DkimKey>, String> {
        match (env::non_empty("DKIM_SELECTOR"), env::non_empty("DKIM_PRIVATE_KEY")) {
            (Some(selector), Some(key)) => DkimKey::parse(&selector, &key).map(Some),
            _ => Ok(None),
        }
    }

    /// Reads an RSA private key as PEM (PKCS #8 or PKCS #1; a line break may
    /// be written `\n`, as one line in an env file) or as base64 DER.
    pub fn parse(selector: &str, key: &str) -> Result<DkimKey, String> {
        let selector = selector.trim();
        if !is_selector(selector) {
            return Err(format!("DKIM_SELECTOR {selector:?} is not a DNS label"));
        }
        let text = key.trim().replace("\\n", "\n");
        let parsed = if text.contains("-----BEGIN") {
            RsaPrivateKey::from_pkcs8_pem(&text).or_else(|_| RsaPrivateKey::from_pkcs1_pem(&text)).ok()
        } else {
            let compact: String = text.split_whitespace().collect();
            BASE64
                .decode(compact)
                .ok()
                .and_then(|der| RsaPrivateKey::from_pkcs8_der(&der).or_else(|_| RsaPrivateKey::from_pkcs1_der(&der)).ok())
        };
        let key = parsed.ok_or("DKIM_PRIVATE_KEY is not an RSA private key in PEM or base64 DER")?;
        let bits = key.n().bits();
        if bits < MIN_KEY_BITS {
            return Err(format!("DKIM_PRIVATE_KEY has {bits} bits; mail servers want at least {MIN_KEY_BITS}"));
        }
        Ok(DkimKey { selector: selector.to_string(), key })
    }

    pub fn selector(&self) -> &str {
        &self.selector
    }

    /// The TXT record value that publishes the public key.
    pub fn record_value(&self) -> String {
        let public = self.key.to_public_key().to_public_key_der().expect("an RSA public key encodes");
        format!("v=DKIM1; k=rsa; p={}", BASE64.encode(public.as_bytes()))
    }

    /// The value of the `DKIM-Signature` header that signs `headers` (as
    /// written, folded or not) and `body` for `domain`, at `timestamp`
    /// (seconds since 1970).
    pub fn sign(&self, domain: &str, headers: &[(String, String)], body: &[u8], timestamp: i64) -> String {
        let signed: Vec<&(String, String)> = SIGNED_HEADERS
            .iter()
            .filter_map(|wanted| headers.iter().find(|(name, _)| name.eq_ignore_ascii_case(wanted)))
            .collect();
        let names: Vec<&str> = signed.iter().map(|(name, _)| name.as_str()).collect();
        let body_hash = BASE64.encode(relaxed_body_hash(body));
        // Line breaks between tags keep the header's lines short; relaxed
        // canonicalization reads each as the space it unfolds to.
        let head = format!(
            "v=1; a=rsa-sha256; c=relaxed/relaxed; d={domain}; s={};\r\n t={timestamp}; bh={body_hash};\r\n h={};\r\n b=",
            self.selector,
            names.join(":")
        );
        let mut data: String = signed.iter().map(|(name, value)| relaxed_header(name, value)).collect();
        data.push_str(relaxed_header("DKIM-Signature", &head).trim_end_matches("\r\n"));
        let signature = SigningKey::<Sha256>::new(self.key.clone()).sign(data.as_bytes()).to_vec();
        let encoded = BASE64.encode(signature);
        let folded: Vec<&str> = encoded.as_bytes().chunks(72).map(|chunk| std::str::from_utf8(chunk).unwrap()).collect();
        format!("{head}{}", folded.join("\r\n "))
    }
}

/// Runs of spaces and tabs as one space.
fn collapse_whitespace(text: &str) -> String {
    let mut collapsed = String::with_capacity(text.len());
    let mut in_run = false;
    for c in text.chars() {
        if c == ' ' || c == '\t' {
            if !in_run {
                collapsed.push(' ');
            }
            in_run = true;
        } else {
            collapsed.push(c);
            in_run = false;
        }
    }
    collapsed
}

/// One header in relaxed canonical form (RFC 6376 §3.4.2): the name in
/// lower case, the value unfolded with its whitespace runs as one space and
/// none at either end, and a line break.
pub fn relaxed_header(name: &str, value: &str) -> String {
    let unfolded = value.replace("\r\n", "");
    format!("{}:{}\r\n", name.trim().to_lowercase(), collapse_whitespace(&unfolded).trim())
}

/// The body in relaxed canonical form (RFC 6376 §3.4.4): whitespace runs as
/// one space and none at a line's end, no empty lines at the end, and a
/// final line break unless the body is empty. It is handed to `emit` a line
/// at a time, so that only the longest line is held besides the body.
fn canonicalize_body(body: &[u8], mut emit: impl FnMut(&[u8])) {
    let mut line = Vec::new();
    // Empty lines are written only once a line with text follows them.
    let mut empty_lines = 0;
    let mut rest = body;
    loop {
        let (raw, next) = match rest.windows(2).position(|pair| pair == b"\r\n") {
            Some(end) => (&rest[..end], Some(&rest[end + 2..])),
            None => (rest, None),
        };
        line.clear();
        for &byte in raw {
            let is_space = byte == b' ' || byte == b'\t';
            if is_space && line.last() == Some(&b' ') {
                continue;
            }
            line.push(if is_space { b' ' } else { byte });
        }
        while line.last() == Some(&b' ') {
            line.pop();
        }
        if line.is_empty() {
            empty_lines += 1;
        } else {
            for _ in 0..empty_lines {
                emit(b"\r\n");
            }
            empty_lines = 0;
            emit(&line);
            emit(b"\r\n");
        }
        match next {
            Some(next) => rest = next,
            None => break,
        }
    }
}

/// The body in relaxed canonical form, written out.
pub fn relaxed_body(body: &[u8]) -> Vec<u8> {
    let mut canonical = Vec::with_capacity(body.len() + 2);
    canonicalize_body(body, |part| canonical.extend_from_slice(part));
    canonical
}

/// The SHA-256 of the body in relaxed canonical form, hashed as it is
/// canonicalized rather than from a copy.
fn relaxed_body_hash(body: &[u8]) -> Vec<u8> {
    let mut hasher = Sha256::new();
    canonicalize_body(body, |part| hasher.update(part));
    hasher.finalize().to_vec()
}

#[cfg(test)]
#[path = "dkim_tests.rs"]
mod tests;
