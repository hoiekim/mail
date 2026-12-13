//! Where the connector is served, and where it may send a browser back to.

use crate::env;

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

/// `MCP_REDIRECT_URIS`, comma-separated: when set, the only redirect URIs
/// (besides loopback ones) a client may register.
fn configured_redirect_uris() -> Vec<String> {
    env::non_empty("MCP_REDIRECT_URIS")
        .map(|list| list.split(',').map(str::trim).filter(|uri| !uri.is_empty()).map(str::to_string).collect())
        .unwrap_or_default()
}

/// Schemes no client may receive a code through: they run script, read
/// local files, or are not an app's to claim.
const REFUSED_SCHEMES: [&str; 15] = [
    "javascript", "data", "vbscript", "file", "blob", "about", "filesystem", "view-source", "ftp", "ws", "wss",
    "mailto", "tel", "sms", "intent",
];

/// Whether a client may register `uri` to receive authorization codes. Any
/// MCP client may connect, so by default that is:
///
/// - an `https` URI: a web client's callback;
/// - an `http` URI on a loopback address, any port: a client on the user's
///   own machine (RFC 8252 §7.3);
/// - a URI in an app's own scheme, such as `cursor://…`: a desktop client
///   (RFC 8252 §7.1), unless the scheme is one of [`REFUSED_SCHEMES`].
///
/// Registration is open, so what keeps a code from reaching someone the user
/// did not mean to connect is the consent page, which names where the code
/// goes, and PKCE. `MCP_REDIRECT_URIS` narrows the list to exact URIs (with
/// loopback ones still allowed) for a server that should serve known
/// clients only.
pub fn is_allowed_redirect_uri(uri: &str) -> bool {
    is_allowed_redirect_uri_with(uri, &configured_redirect_uris())
}

pub fn is_allowed_redirect_uri_with(uri: &str, configured: &[String]) -> bool {
    if uri.is_empty() || uri.len() > MAX_REDIRECT_URI_LENGTH {
        return false;
    }
    let Ok(parsed) = url::Url::parse(uri) else {
        return false;
    };
    // No fragment (RFC 6749 §3.1.2), and nothing that can hide where it goes.
    if parsed.fragment().is_some() || !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    if is_loopback(&parsed) && uri.starts_with("http://") {
        return true;
    }
    if !configured.is_empty() {
        return configured.iter().any(|allowed| allowed == uri);
    }
    match parsed.scheme() {
        "https" => parsed.host_str().is_some_and(|host| !host.is_empty()) && uri.starts_with("https://"),
        "http" => false,
        scheme => !REFUSED_SCHEMES.contains(&scheme) && uri.starts_with(&format!("{scheme}:")),
    }
}

fn is_loopback(parsed: &url::Url) -> bool {
    parsed.scheme() == "http"
        && matches!(
            parsed.host(),
            Some(url::Host::Domain("localhost"))
                | Some(url::Host::Ipv4(std::net::Ipv4Addr::LOCALHOST))
                | Some(url::Host::Ipv6(std::net::Ipv6Addr::LOCALHOST))
        )
}

/// Where a redirect URI sends the browser, as the consent page names it:
/// the host of a web callback, or the app scheme of a desktop one.
pub fn redirect_destination(uri: &str) -> String {
    let Ok(parsed) = url::Url::parse(uri) else {
        return uri.to_string();
    };
    match (parsed.scheme(), parsed.host_str()) {
        ("https", Some(host)) => host.to_string(),
        ("http", Some(host)) => {
            let place = match parsed.port() {
                Some(port) => format!("{host}:{port}"),
                None => host.to_string(),
            };
            // Only a loopback address is this computer; another `http` host is
            // one `MCP_REDIRECT_URIS` let in.
            if is_loopback(&parsed) {
                format!("{place} on this computer")
            } else {
                place
            }
        }
        (scheme, Some(host)) if !host.is_empty() => format!("the app that opens {scheme}:// links ({scheme}://{host})"),
        (scheme, _) => format!("the app that opens {scheme}: links"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn any_web_loopback_or_app_callback_is_allowed() {
        let none: Vec<String> = Vec::new();
        for uri in [
            "https://claude.ai/api/mcp/auth_callback",
            "https://chatgpt.com/connector_platform_oauth_redirect",
            "https://vscode.dev/redirect",
            "https://agent.example/oauth/callback?x=1",
            "http://localhost:33418/callback",
            "http://127.0.0.1:8080/",
            "http://[::1]:9000/cb?x=1",
            "http://localhost/callback",
            "cursor://anysphere.cursor-retrieval/oauth/user-mail/callback",
            "com.example.agent:/oauth2redirect",
        ] {
            assert!(is_allowed_redirect_uri_with(uri, &none), "{uri}");
        }
    }

    #[test]
    fn other_callbacks_are_refused() {
        let none: Vec<String> = Vec::new();
        for uri in [
            "",
            "not a uri",
            "https://user@agent.example/cb",
            "https://agent.example:pw@evil.example/cb",
            "https://agent.example/cb#frag",
            "http://agent.example/cb",
            "http://localhost.evil.example/callback",
            "http://localhost:80@evil.example/",
            "http://user@localhost/cb",
            "http://localhost/cb#frag",
            "http://10.0.0.1/cb",
            "javascript:alert(1)",
            "JavaScript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "file:///etc/passwd",
            "vbscript:msgbox",
            "ws://localhost/cb",
            "mailto:someone@example.com",
        ] {
            assert!(!is_allowed_redirect_uri_with(uri, &none), "{uri}");
        }
        assert!(!is_allowed_redirect_uri_with(&format!("https://agent.example/{}", "a".repeat(2000)), &none));
    }

    #[test]
    fn a_configured_list_is_the_only_one_besides_loopback() {
        let configured = vec!["https://client.example/cb".to_string()];
        assert!(is_allowed_redirect_uri_with("https://client.example/cb", &configured));
        assert!(!is_allowed_redirect_uri_with("https://client.example/cb2", &configured));
        assert!(!is_allowed_redirect_uri_with("https://claude.ai/api/mcp/auth_callback", &configured));
        assert!(!is_allowed_redirect_uri_with("cursor://anysphere.cursor-retrieval/cb", &configured));
        assert!(is_allowed_redirect_uri_with("http://127.0.0.1:8080/cb", &configured));
    }

    #[test]
    fn the_consent_page_names_where_the_code_goes() {
        assert_eq!(redirect_destination("https://claude.ai/api/mcp/auth_callback"), "claude.ai");
        assert_eq!(redirect_destination("http://127.0.0.1:8080/cb"), "127.0.0.1:8080 on this computer");
        assert_eq!(redirect_destination("http://localhost/cb"), "localhost on this computer");
        assert_eq!(redirect_destination("http://agent.internal:8080/cb"), "agent.internal:8080");
        assert_eq!(
            redirect_destination("cursor://anysphere.cursor-retrieval/cb"),
            "the app that opens cursor:// links (cursor://anysphere.cursor-retrieval)"
        );
        assert_eq!(redirect_destination("com.example.agent:/cb"), "the app that opens com.example.agent: links");
    }
}
