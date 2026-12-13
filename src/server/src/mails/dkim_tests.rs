use std::sync::OnceLock;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use openssl::hash::MessageDigest;
use openssl::pkey::{PKey, Public};
use openssl::rsa::Rsa;
use openssl::sign::Verifier;

use super::*;
use crate::heap_peak::peak_while;

/// One 2048-bit key for every test, as PKCS #8 PEM.
fn key_pem() -> &'static str {
    static PEM: OnceLock<String> = OnceLock::new();
    PEM.get_or_init(|| {
        let key = PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap();
        String::from_utf8(key.private_key_to_pem_pkcs8().unwrap()).unwrap()
    })
}

fn key() -> DkimKey {
    DkimKey::parse("mail", key_pem()).unwrap()
}

/// The tags of a signature value, whitespace inside each value removed.
fn tags(signature: &str) -> Vec<(String, String)> {
    signature
        .split(';')
        .filter(|tag| !tag.trim().is_empty())
        .map(|tag| {
            let (name, value) = tag.split_once('=').unwrap();
            (name.trim().to_string(), value.split_whitespace().collect())
        })
        .collect()
}

fn tag<'a>(tags: &'a [(String, String)], name: &str) -> &'a str {
    &tags.iter().find(|(tag, _)| tag == name).unwrap().1
}

/// The public key a TXT record publishes.
fn published_key(record: &str) -> PKey<Public> {
    let der = BASE64.decode(tag(&tags(record), "p")).unwrap();
    PKey::public_key_from_der(&der).unwrap()
}

/// Checks `signature` the way a receiving server does (RFC 6376 §6.1.3):
/// from the header as written, its `b=` value emptied, and the headers its
/// `h=` names.
fn verifies(record: &str, headers: &[(String, String)], body: &[u8], signature: &str) -> bool {
    let tags = tags(signature);
    let body_hash = BASE64.encode(openssl::sha::sha256(&relaxed_body(body)));
    if tag(&tags, "bh") != body_hash {
        return false;
    }
    let mut data = String::new();
    for name in tag(&tags, "h").split(':') {
        let (name, value) = headers.iter().find(|(header, _)| header.eq_ignore_ascii_case(name)).unwrap();
        data.push_str(&relaxed_header(name, value));
    }
    // The signature with its `b=` value left out; `b=` is its last tag.
    let mut offset = 0;
    let mut value_at = None;
    for segment in signature.split(';') {
        if segment.split('=').next().unwrap().trim() == "b" {
            value_at = Some(offset + segment.find('=').unwrap() + 1);
        }
        offset += segment.len() + 1;
    }
    let emptied = &signature[..value_at.unwrap()];
    data.push_str(relaxed_header("DKIM-Signature", emptied).trim_end_matches("\r\n"));
    let key = published_key(record);
    let mut verifier = Verifier::new(MessageDigest::sha256(), &key).unwrap();
    verifier.update(data.as_bytes()).unwrap();
    verifier.verify(&BASE64.decode(tag(&tags, "b")).unwrap()).unwrap()
}

fn headers(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter().map(|(name, value)| (name.to_string(), value.to_string())).collect()
}

#[test]
fn canonicalization_follows_the_rfcs_example() {
    // RFC 6376 §3.4.5.
    let canonical: String =
        [("A", " X"), ("B ", " Y\t\r\n\tZ  ")].iter().map(|(name, value)| relaxed_header(name, value)).collect();
    assert_eq!(canonical, "a:X\r\nb:Y Z\r\n");
    assert_eq!(relaxed_body(b" C \r\nD \t E\r\n\r\n\r\n"), b" C\r\nD E\r\n");
}

#[test]
fn an_empty_body_stays_empty_and_a_last_line_gets_its_break() {
    assert_eq!(relaxed_body(b""), b"");
    assert_eq!(relaxed_body(b"\r\n\r\n"), b"");
    assert_eq!(relaxed_body(b"end"), b"end\r\n");
    // Bytes that aren't UTF-8 are kept as they are.
    assert_eq!(relaxed_body(b"\xff \xfe"), b"\xff \xfe\r\n");
}

#[test]
fn a_signature_verifies_against_the_published_key() {
    let key = key();
    let headers = headers(&[
        ("From", "Ann <ann@example.com>"),
        ("To", "bob@example.org,\r\n carol@example.net"),
        ("Subject", "Hello  there"),
        ("Date", "Thu, 01 Jan 2026 00:00:00 +0000"),
        ("Message-ID", "<1@example.com>"),
        ("MIME-Version", "1.0"),
        ("Content-Type", "text/plain; charset=utf-8"),
        ("X-Not-Signed", "anything"),
    ]);
    let body = b"Hi Bob,\r\n\r\n.see you\r\n\r\n";
    let signature = key.sign("example.com", &headers, body, 1_767_225_600);
    let record = key.record_value();
    assert!(verifies(&record, &headers, body, &signature), "{signature}");

    let tags = tags(&signature);
    assert_eq!(tag(&tags, "d"), "example.com");
    assert_eq!(tag(&tags, "s"), "mail");
    assert_eq!(tag(&tags, "t"), "1767225600");
    assert_eq!(tag(&tags, "c"), "relaxed/relaxed");
    // Only the headers the message has, in a fixed order.
    assert_eq!(tag(&tags, "h"), "From:To:Subject:Date:Message-ID:MIME-Version:Content-Type");
    // Each line of the header stays short.
    assert!(signature.split("\r\n").all(|line| line.len() < 100), "{signature}");

    // A changed body or signed header no longer verifies; an unsigned one
    // may change.
    assert!(!verifies(&record, &headers, b"Hi Eve,\r\n", &signature));
    let mut changed = headers.clone();
    changed[2].1 = "Hello there!".into();
    assert!(!verifies(&record, &changed, body, &signature));
    let mut unsigned = headers.clone();
    unsigned[7].1 = "something else".into();
    assert!(verifies(&record, &unsigned, body, &signature));
    // Whitespace that relaxed canonicalization ignores may change too.
    let mut refolded = headers;
    refolded[2].1 = "Hello\r\n there".into();
    assert!(verifies(&record, &refolded, b"Hi Bob,  \r\n\r\n.see you\r\n", &signature));
}

#[test]
fn the_record_publishes_the_keys_public_half() {
    let record = key().record_value();
    assert!(record.starts_with("v=DKIM1; k=rsa; p="));
    let published = published_key(&record).rsa().unwrap();
    let private = Rsa::private_key_from_pem(key_pem().as_bytes()).unwrap();
    assert_eq!(published.n(), private.n());
    assert_eq!(published.e(), private.e());
}

#[test]
fn a_key_is_read_as_pem_in_either_format_on_one_line_or_as_base64_der() {
    let private = Rsa::private_key_from_pem(key_pem().as_bytes()).unwrap();
    let pkcs1 = String::from_utf8(private.private_key_to_pem().unwrap()).unwrap();
    let one_line = key_pem().trim().replace('\n', "\\n");
    let der = BASE64.encode(private.private_key_to_der().unwrap());
    let expected = key().record_value();
    for written in [key_pem().to_string(), pkcs1, one_line, der] {
        let parsed = DkimKey::parse(" mail ", &written).unwrap_or_else(|error| panic!("{error}: {written}"));
        assert_eq!(parsed.record_value(), expected);
        assert_eq!(parsed.selector(), "mail");
    }
}

#[test]
fn an_unusable_key_or_selector_is_refused() {
    let short = PKey::from_rsa(Rsa::generate(512).unwrap()).unwrap();
    let short = String::from_utf8(short.private_key_to_pem_pkcs8().unwrap()).unwrap();
    assert_eq!(DkimKey::parse("mail", &short).unwrap_err(), "DKIM_PRIVATE_KEY has 512 bits; mail servers want at least 1024");
    assert!(DkimKey::parse("mail", "not a key").is_err());
    // PEM armor around a body that is no key at all.
    let armored = |label: &str| format!("-----BEGIN {label}-----\nAAAA\n-----END {label}-----");
    assert!(DkimKey::parse("mail", &armored("PRIVATE KEY")).is_err());
    assert!(DkimKey::parse("mail", &armored("RSA PRIVATE KEY")).is_err());
    for selector in ["", "a b", "-a", "a.", "a..b", "a;b=c"] {
        assert!(DkimKey::parse(selector, key_pem()).is_err(), "{selector:?}");
    }
    assert_eq!(DkimKey::parse("2026-01.mail", key_pem()).unwrap().selector(), "2026-01.mail");
}

#[test]
fn the_key_never_shows_in_debug_output() {
    let shown = format!("{:?}", key());
    assert_eq!(shown, "DkimKey { selector: \"mail\", .. }");
}

#[test]
fn a_large_body_is_hashed_as_it_is_canonicalized_without_a_copy() {
    let key = key();
    let headers = headers(&[("From", "ann@example.com"), ("Subject", "Large")]);
    // Base64 lines, as a composed body has, and the edges canonicalization
    // changes: runs of whitespace, spaces at a line's end, empty lines
    // between lines and at the end.
    let mut body = b"  A \t run\r\n\r\n\r\nafter empty lines \r\n".to_vec();
    while body.len() < 8 * 1024 * 1024 {
        body.extend_from_slice(&[b'Q'; 76]);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(b"last \t\r\n \r\n\r\n");
    let (signature, peak) = peak_while(|| key.sign("example.com", &headers, &body, 1_767_225_600));
    assert!(peak < 256 * 1024, "{peak} held to sign a body of {}", body.len());
    let canonical = relaxed_body(&body);
    assert!(canonical.starts_with(b" A run\r\n\r\n\r\nafter empty lines\r\nQQ"));
    assert!(canonical.ends_with(b"QQ\r\nlast\r\n"));
    assert_eq!(tag(&tags(&signature), "bh"), BASE64.encode(openssl::sha::sha256(&canonical)));
    assert!(verifies(&key.record_value(), &headers, &body, &signature));
}
