//! Where the connector is served, and where it may send a browser back to.

use crate::env;

/// Claude's OAuth callbacks: claude.ai, and claude.com where it is served.
const CLAUDE_REDIRECT_URIS: [&str; 2] =
    ["https://claude.ai/api/mcp/auth_callback", "https://claude.com/api/mcp/auth_callback"];

/// The longest redirect URI a client may register.
pub const MAX_REDIRECT_URI_LENGTH: usize = 2000;

/// The web app's origin, without a trailing slash: `APP_URL` when set,
/// otherwise `https://<APP_HOSTNAME>` (falling back to `EMAIL_DOMAIN`, as the
/// mail-client autoconfig does). The OAuth issuer and every URL the discovery
/// documents name start with it.
pub fn base_url() -> String {
    if let Some(url) = env::non_empty("APP_URL") {
        return url.trim().trim_end_matches('/').to_string();
    }
    let host = env::non_empty("APP_HOSTNAME").unwrap_or_else(crate::util::get_domain);
    format!("https://{}", host.trim())
}

/// The protected resource: the MCP endpoint, which access tokens name as their audience.
pub fn resource() -> String {
    format!("{}/mcp", base_url())
}

/// Exact redirect URIs `MCP_REDIRECT_URIS` adds, comma-separated.
fn configured_redirect_uris() -> Vec<String> {
    env::non_empty("MCP_REDIRECT_URIS")
        .map(|list| list.split(',').map(str::trim).filter(|uri| !uri.is_empty()).map(str::to_string).collect())
        .unwrap_or_default()
}

/// Whether a client may register `uri` to receive authorization codes:
/// Claude's callbacks, a loopback address on any port (a native client such
/// as Claude Code, RFC 8252), or one `MCP_REDIRECT_URIS` names. Registration
/// is open to anyone, so this list is what keeps a code from being sent to a
/// site that is not a client the user would recognise.
pub fn is_allowed_redirect_uri(uri: &str) -> bool {
    is_allowed_redirect_uri_with(uri, &configured_redirect_uris())
}

pub fn is_allowed_redirect_uri_with(uri: &str, configured: &[String]) -> bool {
    if uri.is_empty() || uri.len() > MAX_REDIRECT_URI_LENGTH {
        return false;
    }
    if CLAUDE_REDIRECT_URIS.contains(&uri) || configured.iter().any(|allowed| allowed == uri) {
        return true;
    }
    is_loopback_redirect_uri(uri)
}

fn is_loopback_redirect_uri(uri: &str) -> bool {
    let Ok(parsed) = url::Url::parse(uri) else {
        return false;
    };
    // The parser lower-cases the scheme; the check below the match keeps the
    // registered spelling lower-case too.
    if parsed.scheme() != "http" || parsed.fragment().is_some() || !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    let loopback = matches!(
        parsed.host(),
        Some(url::Host::Domain("localhost"))
            | Some(url::Host::Ipv4(std::net::Ipv4Addr::LOCALHOST))
            | Some(url::Host::Ipv6(std::net::Ipv6Addr::LOCALHOST))
    );
    loopback && uri.starts_with("http://")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_and_loopback_callbacks_are_allowed() {
        let none: Vec<String> = Vec::new();
        for uri in [
            "https://claude.ai/api/mcp/auth_callback",
            "https://claude.com/api/mcp/auth_callback",
            "http://localhost:33418/callback",
            "http://127.0.0.1:8080/",
            "http://[::1]:9000/cb?x=1",
            "http://localhost/callback",
        ] {
            assert!(is_allowed_redirect_uri_with(uri, &none), "{uri}");
        }
    }

    #[test]
    fn other_callbacks_are_refused() {
        let none: Vec<String> = Vec::new();
        for uri in [
            "",
            "https://evil.example/api/mcp/auth_callback",
            "https://claude.ai/api/mcp/auth_callback/x",
            "https://claude.ai.evil.example/api/mcp/auth_callback",
            "https://localhost/callback",
            "http://localhost.evil.example/callback",
            "http://localhost:80@evil.example/",
            "http://user@localhost/cb",
            "http://localhost/cb#frag",
            "http://10.0.0.1/cb",
            "javascript:alert(1)",
            "claude://callback",
        ] {
            assert!(!is_allowed_redirect_uri_with(uri, &none), "{uri}");
        }
        assert!(!is_allowed_redirect_uri_with(&format!("http://localhost/{}", "a".repeat(2000)), &none));
    }

    #[test]
    fn configured_callbacks_match_exactly() {
        let configured = vec!["https://client.example/cb".to_string()];
        assert!(is_allowed_redirect_uri_with("https://client.example/cb", &configured));
        assert!(!is_allowed_redirect_uri_with("https://client.example/cb2", &configured));
    }
}
