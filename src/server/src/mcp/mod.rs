//! An MCP server at `/mcp` through which any AI agent (Claude, ChatGPT, Cursor,
//! any MCP client) reads and searches a user's mail, and the OAuth 2.1
//! authorization server it signs in through.
//!
//! The connector is read-only. Its tools are in [`tools`], the JSON-RPC
//! endpoint in [`server`], and the sign-in in [`oauth`]: discovery
//! (RFC 9728, RFC 8414), dynamic client registration (RFC 7591), the
//! authorization-code grant with PKCE, and refresh. Every client id, code
//! and token is a value this server signed ([`token`]), and an access token
//! holds only while the account's credential generation is the one it was
//! issued against, so a password change, or the provider revoking a single
//! sign-on account, ends every connector grant with the account's sessions.
//! A grant made through single sign-on also keeps a provider sign-in of its
//! own, re-checked as a web session's is ([`grants`]); nothing else is stored.

pub mod config;
pub mod grants;
pub mod oauth;
mod page;
pub mod server;
pub mod token;
pub mod tools;

use crate::http::request::HttpRequest;
use crate::http::respond::Response;

/// The paths this module answers, lower-cased and without a trailing slash.
const RESOURCE_METADATA: &str = "/.well-known/oauth-protected-resource";
const RESOURCE_METADATA_FOR_MCP: &str = "/.well-known/oauth-protected-resource/mcp";
const AUTHORIZATION_SERVER_METADATA: &str = "/.well-known/oauth-authorization-server";
const REGISTER: &str = "/oauth/register";
const AUTHORIZE: &str = "/oauth/authorize";
const TOKEN: &str = "/oauth/token";
const MCP: &str = "/mcp";

fn normalized(path: &str) -> String {
    let lower = path.to_ascii_lowercase();
    match lower.strip_suffix('/') {
        Some(stripped) if !stripped.is_empty() => stripped.to_string(),
        _ => lower,
    }
}

/// Whether `path` is one this module answers, before the request is routed.
pub fn is_mcp_path(path: &str) -> bool {
    matches!(
        normalized(path).as_str(),
        RESOURCE_METADATA | RESOURCE_METADATA_FOR_MCP | AUTHORIZATION_SERVER_METADATA | REGISTER | AUTHORIZE | TOKEN | MCP
    )
}

/// Whether a request reads the browser's session. Only the consent page and
/// its form post do; discovery, registration, token exchange and `/mcp`
/// carry no browser session.
pub fn uses_session(method: &str, path: &str) -> bool {
    (method == "GET" || method == "HEAD" || method == "POST") && normalized(path) == AUTHORIZE
}

/// Answers a request for one of this module's paths; `None` for any other.
pub async fn handle(req: &mut HttpRequest) -> anyhow::Result<Option<Response>> {
    let path = normalized(&req.path);
    let method = req.method.as_str();
    let get = method == "GET" || method == "HEAD";
    let response = match path.as_str() {
        RESOURCE_METADATA | RESOURCE_METADATA_FOR_MCP if get => oauth::protected_resource_metadata(),
        AUTHORIZATION_SERVER_METADATA if get => oauth::authorization_server_metadata(),
        REGISTER if method == "POST" => oauth::register(req),
        AUTHORIZE if get => oauth::authorize_page(req).await?,
        AUTHORIZE if method == "POST" => oauth::authorize_decision(req).await?,
        TOKEN if method == "POST" => oauth::token(req).await?,
        MCP if method == "POST" => server::handle_post(req).await?,
        MCP => server::method_not_allowed(),
        RESOURCE_METADATA | RESOURCE_METADATA_FOR_MCP | AUTHORIZATION_SERVER_METADATA => oauth::method_not_allowed("GET"),
        REGISTER | TOKEN => oauth::method_not_allowed("POST"),
        AUTHORIZE => oauth::method_not_allowed("GET, POST"),
        _ => return Ok(None),
    };
    Ok(Some(response))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn its_paths_are_matched_without_case_or_a_trailing_slash() {
        for path in ["/mcp", "/MCP/", "/oauth/token", "/.well-known/oauth-protected-resource/mcp", "/oauth/authorize/"] {
            assert!(is_mcp_path(path), "{path}");
        }
        for path in ["/", "/mcpx", "/mcp/tools", "/oauth", "/api/mcp", "/.well-known/openid-configuration"] {
            assert!(!is_mcp_path(path), "{path}");
        }
    }

    #[test]
    fn only_the_consent_page_reads_the_browser_session() {
        for (method, path) in [("GET", "/oauth/authorize"), ("HEAD", "/oauth/authorize"), ("POST", "/OAUTH/AUTHORIZE/")] {
            assert!(uses_session(method, path), "{method} {path}");
        }
        for (method, path) in [
            ("PUT", "/oauth/authorize"),
            ("POST", "/mcp"),
            ("POST", "/oauth/token"),
            ("POST", "/oauth/register"),
            ("GET", "/.well-known/oauth-protected-resource"),
        ] {
            assert!(!uses_session(method, path), "{method} {path}");
        }
    }
}
