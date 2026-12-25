//! Domain helpers shared by every part of the server.

use std::future::Future;
use std::time::Duration;

use crate::env;

/// The mail domain this server serves (`EMAIL_DOMAIN`).
pub fn get_domain() -> String {
    env::non_empty("EMAIL_DOMAIN").unwrap_or_else(|| "mydomain".to_string())
}

fn domain_of(address: &str) -> String {
    address.rsplit('@').next().unwrap_or("").to_lowercase()
}

/// Whether this host is responsible for `address`: `domain` itself or any
/// subdomain under it.
pub fn is_local_address(address: &str, domain: &str) -> bool {
    let domain_in_address = domain_of(address);
    let target = domain.to_lowercase();
    domain_in_address == target || domain_in_address.ends_with(&format!(".{target}"))
}

/// Whether `value` is an absolute http or https URL.
pub fn is_http_url(value: &str) -> bool {
    url::Url::parse(value).is_ok_and(|url| matches!(url.scheme(), "https" | "http"))
}

/// Whether `username` can name a mailbox: a lower-case DNS label.
pub fn is_routable_username(username: &str) -> bool {
    let bytes = username.as_bytes();
    if bytes.is_empty() || bytes.len() > 63 {
        return false;
    }
    let edge = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    edge(bytes[0])
        && edge(bytes[bytes.len() - 1])
        && bytes.iter().all(|&b| edge(b) || b == b'-')
}

/// `None` if `future` has not finished within `ms`.
pub async fn with_timeout<T>(future: impl Future<Output = T>, ms: u64) -> Option<T> {
    tokio::time::timeout(Duration::from_millis(ms), future).await.ok()
}

const UUID_GROUPS: [usize; 5] = [8, 4, 4, 4, 12];

/// Whether `value` is a UUID in the hyphenated 8-4-4-4-12 form, any case.
pub fn is_uuid(value: &str) -> bool {
    let mut parts = value.split('-');
    for expected in UUID_GROUPS {
        match parts.next() {
            Some(part) if part.len() == expected && part.bytes().all(|b| b.is_ascii_hexdigit()) => {}
            _ => return false,
        }
    }
    parts.next().is_none()
}

/// Whether PostgreSQL would read `value` as a UUID: 32 hex digits, a hyphen
/// optional after any group of four, the whole optionally in braces. Guard a
/// path parameter with this before it reaches a UUID column, so a malformed one
/// is refused instead of raising in the query.
pub fn is_postgres_uuid(value: &str) -> bool {
    let inner = match value.strip_prefix('{') {
        Some(rest) => match rest.strip_suffix('}') {
            Some(inner) => inner,
            None => return false,
        },
        None => value,
    };
    let mut bytes = inner.bytes().peekable();
    for group in 0..8 {
        if group > 0 {
            bytes.next_if_eq(&b'-');
        }
        for _ in 0..4 {
            match bytes.next() {
                Some(b) if b.is_ascii_hexdigit() => {}
                _ => return false,
            }
        }
    }
    bytes.next().is_none()
}

/// Eight random hex digits, the fallback id the shared models use.
pub fn get_random_id() -> String {
    let bytes: [u8; 4] = rand::random();
    hex::encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routable_usernames() {
        assert!(is_routable_username("alice"));
        assert!(is_routable_username("a"));
        assert!(is_routable_username("a-1"));
        assert!(is_routable_username("bob-smith"));
        assert!(is_routable_username(&"a".repeat(63)));
        assert!(!is_routable_username("-a"));
        assert!(!is_routable_username("a-"));
        assert!(!is_routable_username("Alice"));
        assert!(!is_routable_username(""));
        assert!(!is_routable_username(&"a".repeat(64)));
        for unroutable in ["al_ice", "a.b", "a b", "alice\n"] {
            assert!(!is_routable_username(unroutable), "{unroutable:?}");
        }
    }

    #[test]
    fn uuids() {
        assert!(is_uuid("123e4567-e89b-12d3-a456-426614174000"));
        assert!(is_uuid("123E4567-E89B-12D3-A456-426614174000"));
        assert!(!is_uuid("123e4567e89b12d3a456426614174000"));
        assert!(!is_uuid("123e4567-e89b-12d3-a456-42661417400g"));
        assert!(!is_uuid(""));
    }

    #[test]
    fn postgres_uuids() {
        for accepted in [
            "123e4567-e89b-12d3-a456-426614174000",
            "123E4567-E89B-12D3-A456-426614174000",
            "123e4567e89b12d3a456426614174000",
            "{123e4567-e89b-12d3-a456-426614174000}",
            "123e-4567-e89b-12d3-a456-4266-1417-4000",
            "{123e4567-e89b12d3-a4564266-14174000}",
        ] {
            assert!(is_postgres_uuid(accepted), "{accepted}");
        }
        for refused in [
            "",
            "{}",
            "not-a-uuid",
            "123e4567e89b12d3a45642661417400",
            "123e4567e89b12d3a4564266141740000",
            "123-e4567-e89b-12d3-a456-426614174000",
            "-123e4567-e89b-12d3-a456-426614174000",
            "123e4567-e89b-12d3-a456-426614174000-",
            "123e4567--e89b-12d3-a456-426614174000",
            "{123e4567-e89b-12d3-a456-426614174000",
            "123e4567-e89b-12d3-a456-426614174000}",
            "urn:uuid:123e4567-e89b-12d3-a456-426614174000",
            " 123e4567-e89b-12d3-a456-426614174000",
            "123e4567-e89b-12d3-a456-42661417400g",
        ] {
            assert!(!is_postgres_uuid(refused), "{refused}");
        }
    }

    #[test]
    fn local_addresses() {
        assert!(is_local_address("a@mail.test", "mail.test"));
        assert!(is_local_address("a@BOB.mail.test", "Mail.Test"));
        assert!(!is_local_address("a@notmail.test", "mail.test"));
    }
}
