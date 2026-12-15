//! The connector's OAuth 2.1 authorization server: discovery, dynamic client
//! registration, the consent page, the token endpoint, and the check of the
//! bearer token every MCP request carries.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use base64::Engine;
use serde_json::{json, Map, Value};

use super::config::{base_url, is_allowed_redirect_uri, redirect_destination, resource};
use super::grants::{check_grant_at, extend_grant, new_grant_id, store_grant, SessionsTable};
use super::page::{render_consent, render_error, ConsentPage};
use super::scopes::{self, Access};
use super::token::{
    client_digest, is_valid_verifier, now, random_id, s256_challenge, Client, Code, Grant, Pending, Signer,
    ACCESS_LIFETIME, CODE_LIFETIME, MAX_TOKEN_LENGTH, REFRESH_LIFETIME, TYP_ACCESS, TYP_CLIENT, TYP_CODE,
    TYP_PENDING, TYP_REFRESH, VIA_PASSWORD, VIA_SSO,
};
use crate::alarm::Alarm;
use crate::auth_client::{login_return_to, Prompt, StartLoginOptions};
use crate::http::session::read_cookie;
use crate::sso::sign_in::{report_start_failure, sso_error_of, CompletedSignIn, SignInRedirect, SsoErrorCode};
use crate::http::rate_limit::{get_client_ip, login_limiter};
use crate::http::request::{read_text_body, HttpRequest, Query, QueryValue};
use crate::http::respond::{json as json_response, redirect, send, Response};
use crate::http::sso_hooks::is_local_login_allowed;
use crate::models::SignedUser;
use crate::postgres::repositories::users::find_user_model_by_id;
use crate::users::{get_user, UserQuery};
use crate::verify_password::verify_password;
use crate::{js, logger};

const NAME: &str = "Mail";
const DEFAULT_CLIENT_NAME: &str = "An MCP client";
const MAX_CLIENT_NAME_CHARS: usize = 100;
const MAX_REDIRECT_URIS: usize = 10;
const MAX_STATE_LENGTH: usize = 2048;
/// The largest form the consent page or the token endpoint reads.
const FORM_LIMIT: usize = 64 * 1024;

/// The cookie a consent waiting on its provider sign-in travels in.
const CONSENT_COOKIE: &str = "__Host-mcp-consent";
/// Browsers keep a cookie of up to 4096 bytes, its name and attributes included.
const MAX_CONSENT_COOKIE_VALUE: usize = 3800;
/// The local path a connector's provider sign-in carries as where it returns
/// to. The callback sees it and finishes the consent instead of starting a
/// browser session; nothing is served there.
pub const SSO_RETURN_PATH: &str = "/oauth/authorize/sso";

const AUTH_METHOD_NONE: &str = "none";
const AUTH_METHOD_POST: &str = "client_secret_post";
const AUTH_METHOD_BASIC: &str = "client_secret_basic";

/// A JSON answer no cache may keep: every OAuth response.
fn oauth_json(body: &Value, status: u16) -> Response {
    json_response(body, status).with_header("Cache-Control", "no-store")
}

fn oauth_error(status: u16, error: &str, description: &str) -> Response {
    oauth_json(&json!({ "error": error, "error_description": description }), status)
}

pub fn method_not_allowed(allow: &str) -> Response {
    oauth_error(405, "invalid_request", "Method not allowed.").with_header("Allow", allow)
}

/// RFC 9728: where the MCP endpoint's tokens come from.
pub fn protected_resource_metadata() -> Response {
    let base = base_url();
    json_response(
        &json!({
            "resource": resource(),
            "authorization_servers": [base],
            "scopes_supported": scopes::SUPPORTED,
            "bearer_methods_supported": ["header"],
            "resource_name": NAME,
        }),
        200,
    )
}

/// RFC 8414: the authorization server's endpoints and what they support.
pub fn authorization_server_metadata() -> Response {
    let base = base_url();
    json_response(
        &json!({
            "issuer": base,
            "authorization_endpoint": format!("{base}/oauth/authorize"),
            "token_endpoint": format!("{base}/oauth/token"),
            "registration_endpoint": format!("{base}/oauth/register"),
            "scopes_supported": scopes::SUPPORTED,
            "response_types_supported": ["code"],
            "response_modes_supported": ["query"],
            "grant_types_supported": ["authorization_code", "refresh_token"],
            "token_endpoint_auth_methods_supported": [AUTH_METHOD_NONE, AUTH_METHOD_POST, AUTH_METHOD_BASIC],
            "code_challenge_methods_supported": ["S256"],
            "authorization_response_iss_parameter_supported": true,
        }),
        200,
    )
}

/// The strings of a JSON array field, or `Err` when it is present and not one.
fn string_list(body: &Map<String, Value>, key: &str) -> Result<Option<Vec<String>>, ()> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => items.iter().map(|item| item.as_str().map(str::to_string).ok_or(())).collect::<Result<_, _>>().map(Some),
        Some(_) => Err(()),
    }
}

/// A client name fit to show: control characters dropped, trimmed, at most
/// [`MAX_CLIENT_NAME_CHARS`].
fn clean_client_name(name: Option<&str>) -> String {
    let cleaned: String = name.unwrap_or("").chars().filter(|c| !c.is_control()).take(MAX_CLIENT_NAME_CHARS).collect();
    let cleaned = js::trim(&cleaned);
    if cleaned.is_empty() {
        DEFAULT_CLIENT_NAME.to_string()
    } else {
        cleaned.to_string()
    }
}

/// RFC 7591 dynamic client registration. Nothing is stored: the client id is
/// the registration, signed.
pub fn register(req: &HttpRequest) -> Response {
    let invalid = |description: &str| oauth_error(400, "invalid_client_metadata", description);
    let Some(body) = req.body_object() else {
        return invalid("The registration must be a JSON object.");
    };
    let Ok(Some(redirect_uris)) = string_list(body, "redirect_uris") else {
        return oauth_error(400, "invalid_redirect_uri", "redirect_uris must list at least one URI.");
    };
    if redirect_uris.is_empty() || redirect_uris.len() > MAX_REDIRECT_URIS {
        return oauth_error(400, "invalid_redirect_uri", "redirect_uris must list one to ten URIs.");
    }
    if let Some(refused) = redirect_uris.iter().find(|uri| !is_allowed_redirect_uri(uri)) {
        logger::info("MCP client registration refused a redirect URI", json!({ "redirect_uri": js::utf16_truncate(refused, 200) }));
        return oauth_error(400, "invalid_redirect_uri", "This server does not send authorization codes to that redirect URI.");
    }
    let auth = match body.get("token_endpoint_auth_method") {
        None | Some(Value::Null) => AUTH_METHOD_NONE,
        Some(Value::String(method)) if [AUTH_METHOD_NONE, AUTH_METHOD_POST, AUTH_METHOD_BASIC].contains(&method.as_str()) => {
            method.as_str()
        }
        Some(_) => return invalid("Unsupported token_endpoint_auth_method."),
    };
    match string_list(body, "grant_types") {
        Ok(None) => {}
        Ok(Some(grants)) if grants.iter().all(|grant| grant == "authorization_code" || grant == "refresh_token") => {}
        _ => return invalid("Only the authorization_code and refresh_token grants are supported."),
    }
    match string_list(body, "response_types") {
        Ok(None) => {}
        Ok(Some(types)) if types.iter().all(|kind| kind == "code") => {}
        _ => return invalid("Only the code response type is supported."),
    }
    let name = match body.get("client_name") {
        None | Some(Value::Null) => clean_client_name(None),
        Some(Value::String(name)) => clean_client_name(Some(name)),
        Some(_) => return invalid("client_name must be a string."),
    };

    let issued_at = now();
    let client = Client { typ: TYP_CLIENT.into(), name: name.clone(), redirect_uris: redirect_uris.clone(), auth: auth.into(), iat: issued_at, jti: random_id() };
    let signer = Signer::current();
    let client_id = signer.seal(&client);
    // The id is the registration: one too long to be opened again would be
    // refused at every later step.
    if client_id.len() > MAX_TOKEN_LENGTH {
        return invalid("The registration is too large: register fewer or shorter redirect URIs.");
    }
    let mut answer = json!({
        "client_id": client_id,
        "client_id_issued_at": issued_at,
        "client_name": name,
        "redirect_uris": redirect_uris,
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": auth,
        "scope": scopes::supported_text(),
    });
    if auth != AUTH_METHOD_NONE {
        answer["client_secret"] = Value::String(signer.client_secret(&client_id));
        answer["client_secret_expires_at"] = json!(0);
    }
    oauth_json(&answer, 201)
}

/// A validated authorization request.
#[derive(Debug, Clone, PartialEq)]
struct AuthorizeRequest {
    client_id: String,
    client: Client,
    redirect_uri: String,
    state: Option<String>,
    code_challenge: String,
    /// The request named its redirect URI, rather than leaving the client's only one.
    redirect_given: bool,
    /// The most the request asked for: what the consent page offers.
    offered: Access,
}

/// Why an authorization request is refused.
#[derive(Debug, Clone, PartialEq)]
enum Refusal {
    /// The client or its redirect URI is not one to send the browser back
    /// to: shown on a page of our own.
    Page(String),
    /// Sent back to the client (RFC 6749 §4.1.2.1).
    Redirect { redirect_uri: String, state: Option<String>, error: &'static str, description: &'static str },
}

/// The parameters an authorization request carries, and the consent form posts back.
const AUTHORIZE_PARAMS: [&str; 8] =
    ["response_type", "client_id", "redirect_uri", "state", "code_challenge", "code_challenge_method", "scope", "resource"];

/// The first of `names` that `query` carries more than once (RFC 6749 §3.1:
/// a parameter must not be repeated).
fn repeated<'a>(query: &Query, names: &[&'a str]) -> Option<&'a str> {
    names.iter().copied().find(|name| matches!(query.get(name), Some(QueryValue::Many(_))))
}

fn without_trailing_slash(value: &str) -> &str {
    value.strip_suffix('/').unwrap_or(value)
}

fn parse_authorize(get: &dyn Fn(&str) -> Option<String>, signer: &Signer) -> Result<AuthorizeRequest, Refusal> {
    let Some(client_id) = get("client_id").filter(|id| !id.is_empty()) else {
        return Err(Refusal::Page("The request names no client.".into()));
    };
    let Some(client) = signer.open::<Client>(&client_id, TYP_CLIENT) else {
        return Err(Refusal::Page("This client is not registered here. Remove the connector and add it again.".into()));
    };
    let given = get("redirect_uri").filter(|uri| !uri.is_empty());
    let redirect_given = given.is_some();
    let redirect_uri = match given {
        Some(uri) => uri,
        None if client.redirect_uris.len() == 1 => client.redirect_uris[0].clone(),
        None => return Err(Refusal::Page("The request names no redirect URI.".into())),
    };
    if !client.redirect_uris.contains(&redirect_uri) || !is_allowed_redirect_uri(&redirect_uri) {
        return Err(Refusal::Page("The redirect URI is not one this client registered.".into()));
    }

    let state = get("state");
    let refuse = |error, description| {
        Err(Refusal::Redirect { redirect_uri: redirect_uri.clone(), state: state.clone(), error, description })
    };
    if state.as_ref().is_some_and(|state| state.len() > MAX_STATE_LENGTH) {
        return refuse("invalid_request", "state is too long.");
    }
    if get("response_type").as_deref() != Some("code") {
        return refuse("unsupported_response_type", "Only the code response type is supported.");
    }
    let challenge = get("code_challenge").unwrap_or_default();
    if get("code_challenge_method").as_deref() != Some("S256") || !is_valid_verifier(&challenge) {
        return refuse("invalid_request", "PKCE with the S256 method is required.");
    }
    let Some(offered) = scopes::requested(get("scope").as_deref()) else {
        return refuse("invalid_scope", "The scopes are mail.read and mail.send.");
    };
    if let Some(requested) = get("resource").filter(|resource| !resource.is_empty()) {
        let ours = resource();
        if without_trailing_slash(&requested) != ours && without_trailing_slash(&requested) != base_url() {
            return refuse("invalid_target", "This server issues tokens for its own MCP endpoint only.");
        }
    }
    Ok(AuthorizeRequest { client_id, client, redirect_uri, state, code_challenge: challenge, redirect_given, offered })
}

/// `redirect_uri` with `pairs` added to its query.
fn with_query(redirect_uri: &str, pairs: &[(&str, &str)]) -> String {
    match url::Url::parse(redirect_uri) {
        Ok(mut url) => {
            {
                let mut query = url.query_pairs_mut();
                for (key, value) in pairs {
                    query.append_pair(key, value);
                }
            }
            url.to_string()
        }
        // Registered URIs were parsed when they were checked; unreachable.
        Err(_) => redirect_uri.to_string(),
    }
}

fn redirect_to(location: &str) -> Response {
    redirect(location, &[])
}

fn refusal_response(refusal: Refusal) -> Response {
    match refusal {
        Refusal::Page(message) => html(render_error(&message), 400, None),
        Refusal::Redirect { redirect_uri, state, error, description } => {
            let iss = base_url();
            let mut pairs = vec![("error", error), ("error_description", description)];
            if let Some(state) = &state {
                pairs.push(("state", state));
            }
            pairs.push(("iss", &iss));
            redirect_to(&with_query(&redirect_uri, &pairs))
        }
    }
}

/// The origin of a redirect URI, which the consent page's form may navigate to.
fn origin_of(uri: &str) -> Option<String> {
    let origin = url::Url::parse(uri).ok()?.origin();
    origin.is_tuple().then(|| origin.ascii_serialization())
}

/// The `form-action` source that lets a form's answer redirect to `uri`: its
/// origin, or for an app's own scheme (`cursor://…`), the scheme.
fn form_action_source(uri: &str) -> Option<String> {
    let parsed = url::Url::parse(uri).ok()?;
    match parsed.scheme() {
        "http" | "https" => origin_of(uri),
        scheme => Some(format!("{scheme}:")),
    }
}

/// An HTML page. With `redirect_uri`, its policy lets the form's answer
/// redirect there: `form-action` governs where a submitted form may end up,
/// redirects included, and the app's own policy allows only itself.
fn html(body: String, status: u16, redirect_uri: Option<&str>) -> Response {
    html_allowing(body, status, &[redirect_uri.unwrap_or_default()])
}

/// An HTML page whose form may lead to these URLs' origins, besides this one.
/// `form-action` holds every redirect the form's answer goes through.
fn html_allowing(body: String, status: u16, urls: &[&str]) -> Response {
    let mut response = send(body, status, "text/html; charset=utf-8");
    response.set_header("Cache-Control", "no-store");
    let mut form_action = "'self'".to_string();
    for origin in urls.iter().filter_map(|url| form_action_source(url)) {
        if !form_action.split(' ').any(|source| source == origin) {
            form_action.push(' ');
            form_action.push_str(&origin);
        }
    }
    response.set_header("Content-Security-Policy", crate::http::content_security_policy(&form_action));
    response
}

/// Where the provider's sign-in page is, while single sign-on is on and the
/// provider can be reached.
async fn provider_sign_in_url() -> Option<String> {
    let sso = crate::sso::get_sso()?;
    sso.client.authorization_endpoint().await.ok()
}

/// The consent page, with `chosen` picked among the access it offers: reading
/// at first, and after a failed attempt what that attempt picked.
async fn consent_response(
    req: &HttpRequest,
    request: &AuthorizeRequest,
    params: &[(&str, String)],
    chosen: Access,
    error: Option<&str>,
    status: u16,
) -> Response {
    let sso_on = crate::sso::get_sso().is_some();
    // The browser's session is what Allow uses only while single sign-on is
    // off and the fields are left empty; after a failed attempt, the fields
    // stay so it can be tried again.
    let signed_in_as = req
        .session
        .user
        .as_ref()
        .filter(|_| !sso_on && error.is_none())
        .map(|user| user.username.clone());
    let redirect_host = redirect_destination(&request.redirect_uri);
    let provider = provider_sign_in_url().await;
    let page = ConsentPage {
        params,
        client_name: &request.client.name,
        redirect_host: &redirect_host,
        signed_in_as: signed_in_as.as_deref(),
        password_form: is_local_login_allowed(),
        sso: sso_on,
        offered: request.offered,
        chosen,
        error,
    };
    // Allowing with single sign-on goes through the provider's sign-in page.
    let urls = [request.redirect_uri.as_str(), provider.as_deref().unwrap_or_default()];
    html_allowing(render_consent(&page), status, &urls)
}

fn carried_params(get: &dyn Fn(&str) -> Option<String>) -> Vec<(&'static str, String)> {
    AUTHORIZE_PARAMS.iter().filter_map(|name| get(name).map(|value| (*name, value))).collect()
}

/// `GET /oauth/authorize`: the consent page.
///
/// The session cookie is `SameSite=Strict`, so when the client opens this
/// page from another site the browser leaves the cookie off and the page
/// cannot tell who is signed in. Its form posts back to this origin, and that
/// request does carry the cookie.
pub async fn authorize_page(req: &mut HttpRequest) -> anyhow::Result<Response> {
    let query = req.query.clone();
    if let Some(name) = repeated(&query, &AUTHORIZE_PARAMS) {
        return Ok(refusal_response(Refusal::Page(format!("The request repeats {name}."))));
    }
    let get = |name: &str| query.get(name).and_then(|value| value.as_str()).map(str::to_string);
    let request = match parse_authorize(&get, &Signer::current()) {
        Ok(request) => request,
        Err(refusal) => return Ok(refusal_response(refusal)),
    };
    let params = carried_params(&get);
    Ok(consent_response(req, &request, &params, Access::Read, None, 200).await)
}

fn is_form(req: &HttpRequest) -> bool {
    req.header("content-type")
        .and_then(|value| value.split(';').next())
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("application/x-www-form-urlencoded"))
}

async fn read_form(req: &mut HttpRequest) -> Result<Query, Response> {
    if !is_form(req) {
        return Err(oauth_error(415, "invalid_request", "Expected a form body."));
    }
    match read_text_body(req, FORM_LIMIT).await {
        Ok(text) => Ok(Query::parse(&text)),
        Err(error) => Err(oauth_error(error.status, "invalid_request", &error.message)),
    }
}

/// The account a consent form's username and password sign in, counted
/// against the same limits as the app's password sign-in.
enum PasswordSignIn {
    User(SignedUser),
    Refused(&'static str),
    Limited,
}

async fn sign_in_with_password(req: &mut HttpRequest, username: &str, password: &str) -> anyhow::Result<PasswordSignIn> {
    let account = js::trim(username).to_lowercase();
    // The limiter reads the attempted identity from the body.
    req.body = json!({ "username": username });
    if login_limiter().check(req).is_some() {
        return Ok(PasswordSignIn::Limited);
    }
    let ip = get_client_ip(req);
    let user = get_user(&UserQuery::username(username)).await?;
    let signed = user.as_ref().and_then(|user| user.get_signed());
    let stored_hash = user.as_ref().and_then(|user| user.password.clone());
    let matches = verify_password(Some(password), stored_hash.as_deref()).await;
    match signed.filter(|_| matches) {
        Some(user) => {
            login_limiter().reset(&ip, Some(&account));
            Ok(PasswordSignIn::User(user))
        }
        None => {
            login_limiter().record_failure(&ip, Some(&account));
            Ok(PasswordSignIn::Refused("Invalid credentials."))
        }
    }
}

/// Whether a form post came from a page of this site: `Sec-Fetch-Site:
/// same-origin`, or, from a browser that sends no `Sec-Fetch-Site`, an
/// `Origin` that is this site's. A post with neither is refused.
fn is_same_origin_post(req: &HttpRequest) -> bool {
    match req.header("sec-fetch-site") {
        Some(site) => site == "same-origin",
        None => req.header("origin").is_some_and(|origin| Some(origin.to_string()) == origin_of(&base_url())),
    }
}

/// `POST /oauth/authorize`: the consent page's answer.
pub async fn authorize_decision(req: &mut HttpRequest) -> anyhow::Result<Response> {
    // Only the consent page itself posts here. Allowing with single sign-on
    // reads no session cookie, so the request has to prove it came from this
    // site: `Sec-Fetch-Site`, or where a browser sends none, `Origin`.
    if !is_same_origin_post(req) {
        return Ok(html(render_error("The request did not come from this site's consent page."), 403, None));
    }
    let form = match read_form(req).await {
        Ok(form) => form,
        Err(refused) => return Ok(refused),
    };
    if let Some(name) = repeated(&form, &AUTHORIZE_PARAMS) {
        return Ok(refusal_response(Refusal::Page(format!("The request repeats {name}."))));
    }
    let get = |name: &str| form.get(name).and_then(|value| value.as_str()).map(str::to_string);
    let signer = Signer::current();
    let request = match parse_authorize(&get, &signer) {
        Ok(request) => request,
        Err(refusal) => return Ok(refusal_response(refusal)),
    };
    let params = carried_params(&get);

    match get("decision").as_deref() {
        Some("allow") => {}
        Some("deny") => {
            return Ok(refusal_response(Refusal::Redirect {
                redirect_uri: request.redirect_uri,
                state: request.state,
                error: "access_denied",
                description: "The user did not allow access.",
            }))
        }
        _ => return Ok(html(render_error("The form was not answered."), 400, None)),
    }
    let Some(chosen) = chosen_access(&form, request.offered) else {
        return Ok(html(render_error("The form picked access the request did not ask for."), 400, None));
    };

    let username = get("username").filter(|value| !js::trim(value).is_empty());
    let password = get("password").filter(|value| !value.is_empty());
    // What the page says: filled-in fields sign in with a password; empty
    // ones mean single sign-on while it is on, and otherwise the browser's
    // password session.
    let user = match (username, password) {
        (Some(username), Some(password)) if is_local_login_allowed() => {
            match sign_in_with_password(req, &username, &password).await? {
                PasswordSignIn::User(user) => user,
                PasswordSignIn::Refused(message) => {
                    return Ok(consent_response(req, &request, &params, chosen, Some(message), 401).await)
                }
                PasswordSignIn::Limited => {
                    let message = "Too many sign-in attempts. Try again later.";
                    return Ok(consent_response(req, &request, &params, chosen, Some(message), 429).await);
                }
            }
        }
        (Some(_), None) | (None, Some(_)) if is_local_login_allowed() => {
            let message = "Enter both your username and password.";
            return Ok(consent_response(req, &request, &params, chosen, Some(message), 401).await);
        }
        // A sign-in at the provider made for this grant alone, whether or not
        // this browser is signed in.
        _ if crate::sso::get_sso().is_some() => {
            return start_sso_consent(req, &signer, &request, &params, chosen).await
        }
        // A browser session started with a password.
        _ => match req.session.user.clone().filter(|_| req.session.auth.is_none()) {
            Some(user) => user,
            None => {
                let message = if is_local_login_allowed() {
                    "Sign in to continue: enter your username and password."
                } else {
                    "Sign in to continue."
                };
                return Ok(consent_response(req, &request, &params, chosen, Some(message), 401).await);
            }
        },
    };

    let code = signer.seal(&Code {
        typ: TYP_CODE.into(),
        sub: user.id.clone(),
        pv: user.password_version.unwrap_or(1),
        cid: client_digest(&request.client_id),
        redirect_uri: request.redirect_uri.clone(),
        challenge: request.code_challenge.clone(),
        scope: chosen.scope(),
        exp: now() + CODE_LIFETIME,
        jti: random_id(),
        auth_time: now(),
        via: VIA_PASSWORD.into(),
        gid: None,
        redirect_given: request.redirect_given,
    });
    logger::info(
        "MCP connector authorized",
        json!({ "user_id": user.id, "client": request.client.name, "via": VIA_PASSWORD, "scope": chosen.scope() }),
    );
    Ok(redirect_to(&code_redirect(&request.redirect_uri, &code, request.state.as_deref())))
}

/// The access the consent form picked: reading when it picked nothing;
/// `None` when it picked something the request did not offer, something
/// unknown, or answered twice.
fn chosen_access(form: &Query, offered: Access) -> Option<Access> {
    match form.get("access") {
        None => Some(Access::Read),
        Some(value) => match value.as_str() {
            Some("read") => Some(Access::Read),
            Some("send") if offered.can_send() => Some(Access::ReadSend),
            _ => None,
        },
    }
}

/// Where the browser goes back to the client with a code.
fn code_redirect(redirect_uri: &str, code: &str, state: Option<&str>) -> String {
    let iss = base_url();
    let mut pairs = vec![("code", code)];
    if let Some(state) = state {
        pairs.push(("state", state));
    }
    pairs.push(("iss", &iss));
    with_query(redirect_uri, &pairs)
}

fn consent_cookie(value: &str, max_age: i64) -> String {
    format!("{CONSENT_COOKIE}={value}; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age={max_age}")
}

/// Allow, with single sign-on: keeps the consent in a cookie and sends the
/// browser to the provider, to come back to [`finish_sso_consent`].
async fn start_sso_consent(
    req: &HttpRequest,
    signer: &Signer,
    request: &AuthorizeRequest,
    params: &[(&str, String)],
    chosen: Access,
) -> anyhow::Result<Response> {
    let Some(sso) = crate::sso::get_sso() else {
        return Ok(consent_response(req, request, params, chosen, Some("Sign in to continue."), 401).await);
    };
    // A fresh sign-in, never a silent one, so the provider's page confirms the
    // account the connection is for.
    let options =
        StartLoginOptions { return_to: Some(SSO_RETURN_PATH.into()), prompt: Some(Prompt::Login), ..Default::default() };
    let started = match sso.client.start_login(&options).await {
        Ok(started) => started,
        Err(error) => {
            let message = if report_start_failure(&error) == SsoErrorCode::Unavailable {
                "The sign-in service cannot be reached. Try again later."
            } else {
                "Single sign-on failed. Try again later."
            };
            return Ok(consent_response(req, request, params, chosen, Some(message), 503).await);
        }
    };
    let login_state = url::Url::parse(&started.redirect_url)
        .ok()
        .and_then(|url| url.query_pairs().find(|(name, _)| name == "state").map(|(_, value)| value.into_owned()))
        .unwrap_or_default();
    let pending = signer.seal(&Pending {
        typ: TYP_PENDING.into(),
        cid: client_digest(&request.client_id),
        client_name: request.client.name.clone(),
        redirect_uri: request.redirect_uri.clone(),
        challenge: request.code_challenge.clone(),
        state: request.state.clone(),
        redirect_given: request.redirect_given,
        login_state,
        exp: now() + CODE_LIFETIME,
        scope: chosen.scope(),
    });
    if pending.len() > MAX_CONSENT_COOKIE_VALUE {
        return Ok(refusal_response(Refusal::Redirect {
            redirect_uri: request.redirect_uri.clone(),
            state: request.state.clone(),
            error: "invalid_request",
            description: "The redirect URI and state are too long to sign in with single sign-on.",
        }));
    }
    let cookies = [started.login_cookie, consent_cookie(&pending, CODE_LIFETIME)];
    Ok(redirect(&started.redirect_url, &cookies))
}

/// Whether `return_to`, as a sign-in carries it, is the connector's return
/// path. A browser sign-in may not ask for it (`GET /api/auth/login`).
pub fn is_connector_return_path(return_to: &str) -> bool {
    let path = return_to.split(['?', '#']).next().unwrap_or_default().to_ascii_lowercase();
    without_trailing_slash(&path) == SSO_RETURN_PATH
}

/// The consent waiting in this browser for the provider sign-in this
/// callback finishes: its cookie opens, its redirect URI is still allowed,
/// and it was made for the sign-in whose `state` the callback carries.
fn pending_consent(req: &HttpRequest) -> Option<Pending> {
    let pending = read_cookie(req.header("cookie"), CONSENT_COOKIE)
        .and_then(|value| Signer::current().open::<Pending>(&value, TYP_PENDING))?;
    let state = req.query.get("state").and_then(QueryValue::as_str)?;
    (is_allowed_redirect_uri(&pending.redirect_uri) && !pending.login_state.is_empty() && pending.login_state == state)
        .then_some(pending)
}

/// Sends the browser back to a waiting consent's client with an error (RFC
/// 6749 §4.1.2.1, with `iss` as RFC 9207 has it), setting `cookies`.
fn consent_error(pending: &Pending, error: &str, description: &str, cookies: &[String]) -> Response {
    let iss = base_url();
    let mut pairs = vec![("error", error), ("error_description", description)];
    if let Some(state) = &pending.state {
        pairs.push(("state", state));
    }
    pairs.push(("iss", &iss));
    redirect(&with_query(&pending.redirect_uri, &pairs), cookies)
}

/// Whether a completed provider sign-in was made for a connector's consent.
pub fn is_connector_sign_in(done: &CompletedSignIn) -> bool {
    is_connector_return_path(&done.return_to)
}

/// `GET /api/auth/callback` for a sign-in [`start_sso_consent`] started that
/// did not complete: `refused` is the answer a browser sign-in would get.
/// Sends the browser back to the client with the error, as RFC 6749
/// §4.1.2.1 has it, when the consent it was for is still waiting; `None`
/// for any other sign-in, or a consent that has expired.
pub fn fail_sso_consent(req: &HttpRequest, refused: &SignInRedirect) -> Option<Response> {
    if !login_return_to(req.header("cookie")).is_some_and(|path| is_connector_return_path(&path)) {
        return None;
    }
    let pending = pending_consent(req)?;
    let (error, description) = match sso_error_of(&refused.location) {
        Some("unavailable") => ("temporarily_unavailable", "The sign-in service cannot be reached."),
        Some("failed" | "invalid_token") | None => ("server_error", "Single sign-on failed."),
        Some(_) => ("access_denied", "Single sign-on did not sign in an account that can connect."),
    };
    logger::info("A connector's single sign-on did not complete", json!({ "component": "mcp", "reason": error }));
    let mut cookies = refused.cookies.clone();
    cookies.push(consent_cookie("", 0));
    Some(consent_error(&pending, error, description, &cookies))
}

/// `GET /api/auth/callback` for a sign-in [`start_sso_consent`] started:
/// keeps what the provider gave in the grant's own row, and sends the browser
/// back to the client with a code. The browser's own session, if any, is
/// left as it was. A sign-in that is not the one a waiting consent started
/// finishes nothing.
pub async fn finish_sso_consent(req: &HttpRequest, done: &CompletedSignIn) -> anyhow::Result<Response> {
    let clear = [done.clear_cookie.clone(), consent_cookie("", 0)];
    let Some(pending) = pending_consent(req) else {
        let mut response = html(
            render_error("The connection request has expired. Start connecting again from the app you were connecting."),
            400,
            None,
        );
        for cookie in &clear {
            response.append_header("Set-Cookie", cookie.clone());
        }
        return Ok(response);
    };
    if done.auth.refresh_token.as_deref().is_none_or(str::is_empty) {
        logger::warn("A connector's single sign-on came back without a refresh token", json!({ "component": "mcp" }));
        let description = "The sign-in service gave nothing to keep access checked with.";
        return Ok(consent_error(&pending, "server_error", description, &clear));
    }

    let consented = now();
    let gid = new_grant_id();
    if let Err(error) = store_grant(&gid, &done.user, &done.auth, (consented + CODE_LIFETIME) * 1000).await {
        logger::error_with("Storing a connector grant failed", json!({ "component": "mcp", "user_id": done.user.id }), &error);
        Alarm::error("mcp.grant_store_failed", "Connector grant failed", format!("**Error:** {error}"))
            .detail(error.to_string())
            .spawn();
        return Ok(consent_error(&pending, "server_error", "The connection could not be saved. Try again later.", &clear));
    }
    let code = Signer::current().seal(&Code {
        typ: TYP_CODE.into(),
        sub: done.user.id.clone(),
        pv: done.user.password_version.unwrap_or(1),
        cid: pending.cid.clone(),
        redirect_uri: pending.redirect_uri.clone(),
        challenge: pending.challenge.clone(),
        scope: scopes::granted(&pending.scope).scope(),
        exp: consented + CODE_LIFETIME,
        jti: random_id(),
        auth_time: consented,
        via: VIA_SSO.into(),
        gid: Some(gid),
        redirect_given: pending.redirect_given,
    });
    logger::info(
        "MCP connector authorized",
        json!({ "user_id": done.user.id, "client": pending.client_name, "via": VIA_SSO, "scope": pending.scope }),
    );
    Ok(redirect(&code_redirect(&pending.redirect_uri, &code, pending.state.as_deref()), &clear))
}

/// Codes already redeemed, until they expire: a code is good once. Kept in
/// memory, so it holds per server process; a replayed code still needs its
/// PKCE verifier.
fn redeemed_codes() -> &'static Mutex<HashMap<String, i64>> {
    static CODES: OnceLock<Mutex<HashMap<String, i64>>> = OnceLock::new();
    CODES.get_or_init(Default::default)
}

/// Marks a code redeemed; `false` when it already was.
fn redeem(code: &Code) -> bool {
    let mut codes = redeemed_codes().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let now = now();
    codes.retain(|_, exp| *exp > now);
    codes.insert(code.jti.clone(), code.exp).is_none()
}

/// The credentials a token request presents: `Authorization: Basic`, or the form's fields.
fn client_credentials(req: &HttpRequest, form: &Query) -> Result<(Option<String>, Option<String>, bool), ()> {
    let field = |name: &str| form.get(name).and_then(|value| value.as_str()).map(str::to_string);
    let basic = req.header("authorization").and_then(|value| {
        let (scheme, rest) = value.split_once(' ')?;
        scheme.eq_ignore_ascii_case("basic").then(|| rest.trim().to_string())
    });
    let Some(basic) = basic else {
        return Ok((field("client_id"), field("client_secret"), false));
    };
    let decoded = base64::engine::general_purpose::STANDARD.decode(basic).map_err(|_| ())?;
    let decoded = String::from_utf8(decoded).map_err(|_| ())?;
    let (id, secret) = decoded.split_once(':').ok_or(())?;
    // RFC 6749 §2.3.1: both are form-encoded before they are joined.
    let decode = |value: &str| url::form_urlencoded::parse(format!("v={value}").as_bytes()).next().map(|(_, v)| v.into_owned());
    Ok((decode(id), decode(secret), true))
}

fn invalid_client(basic: bool) -> Response {
    let response = oauth_error(401, "invalid_client", "Client authentication failed.");
    if basic {
        response.with_header("WWW-Authenticate", "Basic realm=\"Mail\"")
    } else {
        response
    }
}

/// Whether a grant obtained `via` a way of signing in still holds under the
/// server's sign-in mode, as a web session started the same way would
/// (`sso::session::enforce_sso_session`): a password grant ends once
/// password sign-in is off, and a single sign-on grant once single sign-on is.
fn sign_in_still_allowed(via: &str, local_login_allowed: bool, sso_on: bool) -> bool {
    match via {
        VIA_PASSWORD => local_login_allowed,
        VIA_SSO => sso_on,
        _ => false,
    }
}

/// The account a grant was issued for, while the grant still holds: the way
/// the user signed in is still allowed, the account exists, its credential
/// generation is not newer than the one the grant was issued against, and a
/// grant from single sign-on still passes its re-check with the provider
/// (`grants`).
async fn current_user(sub: &str, pv: i64, via: &str, gid: Option<&str>) -> anyhow::Result<Option<SignedUser>> {
    let sso = crate::sso::get_sso();
    if !sign_in_still_allowed(via, is_local_login_allowed(), sso.is_some()) {
        return Ok(None);
    }
    let Some(row) = find_user_model_by_id(sub).await? else {
        return Ok(None);
    };
    if row.password_version.unwrap_or(1) > pv {
        return Ok(None);
    }
    if via == VIA_SSO {
        let Some(gid) = gid else {
            return Ok(None);
        };
        if !check_grant_at(&SessionsTable, sso.as_deref(), gid, sub, js::now_ms()).await? {
            return Ok(None);
        }
    }
    Ok(Some(SignedUser {
        id: row.user_id,
        email: row.email.unwrap_or_default(),
        username: row.username,
        token: None,
        expiry: None,
        password_version: Some(pv),
    }))
}

/// What a grant's tokens carry from the consent that started it.
struct Consent<'a> {
    sub: &'a str,
    pv: i64,
    cid: &'a str,
    auth_time: i64,
    via: &'a str,
    gid: Option<&'a str>,
    /// What the user allowed. Copied, never widened, on every refresh.
    access: Access,
}

/// When the grant started by a consent at `auth_time` ends, refreshes
/// included, and when an access token issued `now` expires: an hour later,
/// or at that end if it comes first.
fn deadlines(auth_time: i64, now: i64) -> (i64, i64) {
    let end = auth_time + REFRESH_LIFETIME;
    (end, (now + ACCESS_LIFETIME).min(end))
}

fn issue_tokens(signer: &Signer, consent: &Consent) -> Response {
    let now = now();
    let (end, access_exp) = deadlines(consent.auth_time, now);
    let grant = |typ: &str, exp: i64| Grant {
        typ: typ.into(),
        sub: consent.sub.into(),
        pv: consent.pv,
        cid: consent.cid.into(),
        aud: resource(),
        scope: consent.access.scope(),
        exp,
        auth_time: consent.auth_time,
        via: consent.via.into(),
        gid: consent.gid.map(str::to_string),
    };
    oauth_json(
        &json!({
            "access_token": signer.seal(&grant(TYP_ACCESS, access_exp)),
            "token_type": "Bearer",
            "expires_in": access_exp - now,
            "refresh_token": signer.seal(&grant(TYP_REFRESH, end)),
            "scope": consent.access.scope(),
        }),
        200,
    )
}

/// `POST /oauth/token`: redeems a code, or a refresh token, for tokens.
pub async fn token(req: &mut HttpRequest) -> anyhow::Result<Response> {
    let form = match read_form(req).await {
        Ok(form) => form,
        Err(refused) => return Ok(refused),
    };
    const TOKEN_PARAMS: [&str; 7] =
        ["grant_type", "code", "redirect_uri", "code_verifier", "refresh_token", "client_id", "client_secret"];
    if let Some(name) = repeated(&form, &TOKEN_PARAMS) {
        return Ok(oauth_error(400, "invalid_request", &format!("{name} must not be repeated.")));
    }
    let field = |name: &str| form.get(name).and_then(|value| value.as_str()).map(str::to_string);
    let Ok((client_id, client_secret, basic)) = client_credentials(req, &form) else {
        return Ok(invalid_client(true));
    };
    let signer = Signer::current();
    let Some(client_id) = client_id else {
        return Ok(invalid_client(basic));
    };
    let Some(client) = signer.open::<Client>(&client_id, TYP_CLIENT) else {
        return Ok(invalid_client(basic));
    };
    if client.auth != AUTH_METHOD_NONE && !client_secret.is_some_and(|secret| signer.is_client_secret(&client_id, &secret)) {
        return Ok(invalid_client(basic));
    }
    let cid = client_digest(&client_id);
    let invalid_grant = |description: &str| oauth_error(400, "invalid_grant", description);

    match field("grant_type").as_deref() {
        Some("authorization_code") => {
            let Some(code) = field("code").and_then(|code| signer.open::<Code>(&code, TYP_CODE)) else {
                return Ok(invalid_grant("The code is not valid or has expired."));
            };
            if code.cid != cid {
                return Ok(invalid_grant("The code was issued to another client."));
            }
            match field("redirect_uri") {
                Some(uri) if uri != code.redirect_uri => {
                    return Ok(invalid_grant("redirect_uri does not match the authorization request."));
                }
                None if code.redirect_given => {
                    return Ok(invalid_grant("redirect_uri is required: the authorization request named one."));
                }
                _ => {}
            }
            let verifier = field("code_verifier").unwrap_or_default();
            if !is_valid_verifier(&verifier) || s256_challenge(&verifier) != code.challenge {
                return Ok(invalid_grant("The PKCE code verifier does not match."));
            }
            if !redeem(&code) {
                return Ok(invalid_grant("The code has already been used."));
            }
            if current_user(&code.sub, code.pv, &code.via, code.gid.as_deref()).await?.is_none() {
                return Ok(invalid_grant("The account is no longer available."));
            }
            // The grant's row lasts as long as the grant from now on.
            if let Some(gid) = &code.gid {
                let (end, _) = deadlines(code.auth_time, now());
                if !extend_grant(gid, end * 1000).await? {
                    return Ok(invalid_grant("The account is no longer available."));
                }
            }
            let consent = Consent {
                sub: &code.sub,
                pv: code.pv,
                cid: &cid,
                auth_time: code.auth_time,
                via: &code.via,
                gid: code.gid.as_deref(),
                access: scopes::granted(&code.scope),
            };
            Ok(issue_tokens(&signer, &consent))
        }
        Some("refresh_token") => {
            let Some(refresh) = field("refresh_token").and_then(|token| signer.open::<Grant>(&token, TYP_REFRESH)) else {
                return Ok(invalid_grant("The refresh token is not valid or has expired."));
            };
            if refresh.cid != cid {
                return Ok(invalid_grant("The refresh token was issued to another client."));
            }
            let current = current_user(&refresh.sub, refresh.pv, &refresh.via, refresh.gid.as_deref());
            if refresh.aud != resource() || current.await?.is_none() {
                return Ok(invalid_grant("The grant has been revoked."));
            }
            let consent = Consent {
                sub: &refresh.sub,
                pv: refresh.pv,
                cid: &cid,
                auth_time: refresh.auth_time,
                via: &refresh.via,
                gid: refresh.gid.as_deref(),
                access: scopes::granted(&refresh.scope),
            };
            Ok(issue_tokens(&signer, &consent))
        }
        Some(_) => Ok(oauth_error(400, "unsupported_grant_type", "Only authorization_code and refresh_token are supported.")),
        None => Ok(oauth_error(400, "invalid_request", "grant_type is required.")),
    }
}

/// What a request's bearer token proves.
pub enum Bearer {
    /// No `Authorization: Bearer` header.
    Missing,
    /// A token that is not one of ours, has expired, or whose grant was revoked.
    Invalid,
    /// The account the grant is for, and what the user allowed it.
    User(SignedUser, Access),
}

/// Checks the access token an MCP request carries.
pub async fn authenticate(req: &HttpRequest) -> anyhow::Result<Bearer> {
    let token = req.header("authorization").and_then(|value| {
        let (scheme, rest) = value.split_once(' ')?;
        scheme.eq_ignore_ascii_case("bearer").then(|| rest.trim().to_string())
    });
    let Some(token) = token else {
        return Ok(Bearer::Missing);
    };
    let Some(grant) = Signer::current().open::<Grant>(&token, TYP_ACCESS) else {
        return Ok(Bearer::Invalid);
    };
    if grant.aud != resource() {
        return Ok(Bearer::Invalid);
    }
    Ok(match current_user(&grant.sub, grant.pv, &grant.via, grant.gid.as_deref()).await? {
        Some(user) => Bearer::User(user, scopes::granted(&grant.scope)),
        None => Bearer::Invalid,
    })
}

/// The `WWW-Authenticate` challenge that sends a client to discovery.
pub fn bearer_challenge(invalid: bool) -> String {
    let mut challenge = format!(
        "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource\", scope=\"{}\"",
        base_url(),
        scopes::supported_text()
    );
    if invalid {
        challenge.push_str(", error=\"invalid_token\"");
    }
    challenge
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "TEST_SECRET_DO_NOT_USE";
    const CALLBACK: &str = "https://claude.ai/api/mcp/auth_callback";
    const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

    fn client_id(signer: &Signer, redirect_uris: &[&str]) -> String {
        signer.seal(&Client {
            typ: TYP_CLIENT.into(),
            name: "Claude".into(),
            redirect_uris: redirect_uris.iter().map(|uri| uri.to_string()).collect(),
            auth: AUTH_METHOD_NONE.into(),
            iat: 0,
            jti: random_id(),
        })
    }

    fn params(signer: &Signer) -> HashMap<&'static str, String> {
        HashMap::from([
            ("response_type", "code".to_string()),
            ("client_id", client_id(signer, &[CALLBACK])),
            ("redirect_uri", CALLBACK.to_string()),
            ("state", "xyz".to_string()),
            ("code_challenge", CHALLENGE.to_string()),
            ("code_challenge_method", "S256".to_string()),
            ("scope", scopes::READ.to_string()),
        ])
    }

    fn parse(params: &HashMap<&'static str, String>, signer: &Signer) -> Result<AuthorizeRequest, Refusal> {
        parse_authorize(&|name| params.get(name).cloned(), signer)
    }

    fn redirect_error(result: Result<AuthorizeRequest, Refusal>) -> &'static str {
        match result {
            Err(Refusal::Redirect { error, .. }) => error,
            other => panic!("expected a redirect, got {other:?}"),
        }
    }

    #[test]
    fn a_complete_request_is_accepted() {
        let signer = Signer::from_secret(SECRET);
        let request = parse(&params(&signer), &signer).unwrap();
        assert_eq!(request.redirect_uri, CALLBACK);
        assert_eq!(request.state.as_deref(), Some("xyz"));
        assert_eq!(request.code_challenge, CHALLENGE);
    }

    #[test]
    fn an_unknown_client_or_redirect_uri_is_never_redirected_to() {
        let signer = Signer::from_secret(SECRET);
        let mut forged = params(&signer);
        forged.insert("client_id", client_id(&Signer::from_secret("OTHER_TEST_SECRET"), &[CALLBACK]));
        assert!(matches!(parse(&forged, &signer), Err(Refusal::Page(_))));

        let mut elsewhere = params(&signer);
        elsewhere.insert("redirect_uri", "https://claude.com/api/mcp/auth_callback".into());
        assert!(matches!(parse(&elsewhere, &signer), Err(Refusal::Page(_))));

        // A client registered with a URI the policy does not allow (a client
        // id signed before the policy was narrowed, say).
        let mut stale = params(&signer);
        stale.insert("client_id", client_id(&signer, &["http://agent.example/cb"]));
        stale.insert("redirect_uri", "http://agent.example/cb".into());
        assert!(matches!(parse(&stale, &signer), Err(Refusal::Page(_))));
    }

    #[test]
    fn pkce_s256_is_required() {
        let signer = Signer::from_secret(SECRET);
        let mut plain = params(&signer);
        plain.insert("code_challenge_method", "plain".into());
        assert_eq!(redirect_error(parse(&plain, &signer)), "invalid_request");
        let mut missing = params(&signer);
        missing.remove("code_challenge");
        assert_eq!(redirect_error(parse(&missing, &signer)), "invalid_request");
    }

    #[test]
    fn other_response_types_scopes_and_resources_are_refused() {
        let signer = Signer::from_secret(SECRET);
        let mut token = params(&signer);
        token.insert("response_type", "token".into());
        assert_eq!(redirect_error(parse(&token, &signer)), "unsupported_response_type");
        let mut scope = params(&signer);
        scope.insert("scope", "mail.read mail.delete".into());
        assert_eq!(redirect_error(parse(&scope, &signer)), "invalid_scope");
        let mut resource = params(&signer);
        resource.insert("resource", "https://elsewhere.example/mcp".into());
        assert_eq!(redirect_error(parse(&resource, &signer)), "invalid_target");
    }

    #[test]
    fn a_request_offers_sending_only_when_it_asks_for_it() {
        let signer = Signer::from_secret(SECRET);
        assert_eq!(parse(&params(&signer), &signer).unwrap().offered, Access::Read);
        let mut none = params(&signer);
        none.remove("scope");
        assert_eq!(parse(&none, &signer).unwrap().offered, Access::Read);
        let mut both = params(&signer);
        both.insert("scope", "mail.read mail.send".into());
        assert_eq!(parse(&both, &signer).unwrap().offered, Access::ReadSend);
    }

    #[test]
    fn the_form_picks_reading_unless_it_picks_offered_sending() {
        let picked = |body: &str, offered| chosen_access(&Query::parse(body), offered);
        assert_eq!(picked("decision=allow", Access::ReadSend), Some(Access::Read));
        assert_eq!(picked("access=read", Access::ReadSend), Some(Access::Read));
        assert_eq!(picked("access=send", Access::ReadSend), Some(Access::ReadSend));
        assert_eq!(picked("access=read", Access::Read), Some(Access::Read));
        // Sending the request did not ask for, something unknown, or two answers.
        assert_eq!(picked("access=send", Access::Read), None);
        assert_eq!(picked("access=write", Access::ReadSend), None);
        assert_eq!(picked("access=", Access::ReadSend), None);
        assert_eq!(picked("access=read&access=send", Access::ReadSend), None);
    }

    #[test]
    fn the_challenge_names_every_scope() {
        assert!(bearer_challenge(false).ends_with("scope=\"mail.read mail.send\""));
        assert!(bearer_challenge(true).ends_with("scope=\"mail.read mail.send\", error=\"invalid_token\""));
    }

    #[test]
    fn the_only_registered_redirect_uri_is_the_default() {
        let signer = Signer::from_secret(SECRET);
        let mut implied = params(&signer);
        implied.remove("redirect_uri");
        assert_eq!(parse(&implied, &signer).unwrap().redirect_uri, CALLBACK);
    }

    #[test]
    fn redirects_keep_the_client_query() {
        assert_eq!(
            with_query("http://localhost:3000/cb?a=1", &[("code", "c d"), ("state", "s")]),
            "http://localhost:3000/cb?a=1&code=c+d&state=s"
        );
        assert_eq!(origin_of("http://localhost:3000/cb").as_deref(), Some("http://localhost:3000"));
        assert_eq!(origin_of(CALLBACK).as_deref(), Some("https://claude.ai"));
    }

    #[test]
    fn only_the_connector_return_path_is_one() {
        for path in [SSO_RETURN_PATH, "/oauth/authorize/sso/", "/OAuth/Authorize/SSO", "/oauth/authorize/sso?x=1"] {
            assert!(is_connector_return_path(path), "{path}");
        }
        for path in ["/", "/oauth/authorize", "/oauth/authorize/ssox", "/x/oauth/authorize/sso"] {
            assert!(!is_connector_return_path(path), "{path}");
        }
    }

    #[test]
    fn a_repeated_parameter_is_found() {
        let query = Query::parse("scope=mail.read&scope=mail.send&state=a");
        assert_eq!(repeated(&query, &AUTHORIZE_PARAMS), Some("scope"));
        assert_eq!(repeated(&Query::parse("scope=mail.read&state=a"), &AUTHORIZE_PARAMS), None);
    }

    #[test]
    fn a_code_is_redeemed_once() {
        let code = Code {
            typ: TYP_CODE.into(),
            sub: "u".into(),
            pv: 1,
            cid: "c".into(),
            redirect_uri: CALLBACK.into(),
            challenge: CHALLENGE.into(),
            scope: scopes::READ.into(),
            exp: now() + 60,
            jti: random_id(),
            auth_time: now(),
            via: VIA_PASSWORD.into(),
            gid: None,
            redirect_given: true,
        };
        assert!(redeem(&code));
        assert!(!redeem(&code));
    }

    #[test]
    fn a_grant_ends_a_fixed_time_after_consent_however_often_it_is_refreshed() {
        let consented = 1_000_000;
        // Just after consent: an hour of access, the grant's full span.
        assert_eq!(deadlines(consented, consented), (consented + REFRESH_LIFETIME, consented + ACCESS_LIFETIME));
        // A refresh late in the grant does not extend it, and the access
        // token ends with it.
        let late = consented + REFRESH_LIFETIME - 60;
        assert_eq!(deadlines(consented, late), (consented + REFRESH_LIFETIME, consented + REFRESH_LIFETIME));
    }

    #[test]
    fn a_grant_ends_when_the_way_it_signed_in_is_turned_off() {
        assert!(sign_in_still_allowed(VIA_PASSWORD, true, false));
        assert!(sign_in_still_allowed(VIA_PASSWORD, true, true));
        assert!(!sign_in_still_allowed(VIA_PASSWORD, false, true));
        assert!(sign_in_still_allowed(VIA_SSO, false, true));
        assert!(!sign_in_still_allowed(VIA_SSO, true, false));
        assert!(!sign_in_still_allowed("other", true, true));
    }

    #[test]
    fn client_names_are_cleaned() {
        assert_eq!(clean_client_name(Some("  Claude\u{0}\n ")), "Claude");
        assert_eq!(clean_client_name(Some("   ")), DEFAULT_CLIENT_NAME);
        assert_eq!(clean_client_name(None), DEFAULT_CLIENT_NAME);
        assert_eq!(clean_client_name(Some(&"x".repeat(500))).chars().count(), MAX_CLIENT_NAME_CHARS);
    }
}
