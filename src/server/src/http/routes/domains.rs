//! `/api/domains/*`: the domains a user owns or views, claims on new ones
//! and their DNS verification, and the viewer role (`routes/domains`).

use std::sync::OnceLock;

use serde::Serialize;
use serde_json::{json, Value};

use super::route::{auth_required, dispatch, ApiResponse, Reply, Route};
use crate::domain_recheck::{recheck_domain, release_at, Recheck};
use crate::domains::{
    check_verification_record, current_resolver, is_in_served_zone, mail_servers_of, new_verification_token,
    normalize_domain_name, served_zone, verification_record, DnsResolver, MailServer, VerificationCheck,
    VerificationRecord,
};
use crate::http::request::HttpRequest;
use crate::http::respond::Response;
use crate::logger;
use crate::mails::direct_records::direct_records;
use crate::mails::mailgun_domains::{
    add_verified_domain, remove_released_domain, DomainApiError, MailgunApi, SendingStatus,
};
use crate::mails::smtp_delivery::DirectDelivery;
use crate::models::SignedUser;
use crate::postgres::repositories::domains::{
    add_claim, delete_claim, delete_owned_domain, find_domain, get_claim, get_domain_access, grant_viewer,
    list_claims, list_domain_access, list_domain_viewers, promote_claim, revoke_role, set_sends_via, AddClaimResult,
    DomainAccess, DomainClaim, DomainRole, GrantViewerResult, KeptRecord, PromoteClaimResult, SendsVia, VerifiedDomain,
    DOMAIN_COUNT_MAX, DOMAIN_VIEWER_COUNT_MAX, RECORD_MISSING_DAYS,
};
use crate::postgres::repositories::users::find_user_by_username;

/// How long Verify waits for the new domain to be added to Mailgun.
const MAILGUN_ADD_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// A domain as the user sees it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DomainEntry {
    pub name: String,
    pub role: &'static str,
    pub owner: String,
    pub managed_by_server: bool,
    pub verified_at: Option<String>,
    /// The viewers' usernames, shown to the owner only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub viewers: Option<Vec<String>>,
    /// How its mail goes out, `mailgun` or `smtp`, shown to the owner only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sends_via: Option<&'static str>,
    /// The record a verified domain keeps in DNS, shown to the owner only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification: Option<VerificationEntry>,
}

/// The verification record a verified domain keeps in DNS, and what this
/// server last found of it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerificationEntry {
    pub record: VerificationRecord,
    /// When it was last looked for; `null` before the first look.
    pub checked_at: Option<String>,
    /// Since when it has been missing; `null` while it is in place.
    pub missing_since: Option<String>,
    /// When the domain is released unless the record is back by then.
    pub release_at: Option<String>,
}

fn to_verification_entry(name: &str, kept: &KeptRecord) -> VerificationEntry {
    VerificationEntry {
        record: verification_record(name, &kept.token),
        checked_at: kept.checked_at.clone(),
        missing_since: kept.missing_since.clone(),
        release_at: kept.missing_since.as_deref().and_then(release_at),
    }
}

/// A claim not verified yet, with the record that proves it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DomainClaimEntry {
    pub name: String,
    pub record: VerificationRecord,
    pub created_at: String,
}

fn to_claim_entry(claim: &DomainClaim) -> DomainClaimEntry {
    DomainClaimEntry {
        name: claim.name.clone(),
        record: verification_record(&claim.name, &claim.token),
        created_at: claim.created_at.clone(),
    }
}

async fn to_domain_entry(access: &DomainAccess) -> anyhow::Result<DomainEntry> {
    let (viewers, sends_via) = match access.role {
        DomainRole::Owner => (
            Some(list_domain_viewers(&access.domain_id).await?.into_iter().map(|viewer| viewer.username).collect()),
            Some(access.sends_via.as_str()),
        ),
        DomainRole::Viewer => (None, None),
    };
    Ok(DomainEntry {
        name: access.name.clone(),
        role: access.role.as_str(),
        owner: access.owner_username.clone(),
        managed_by_server: is_in_served_zone(&access.name),
        verified_at: access.verified_at.clone(),
        verification: match access.role {
            DomainRole::Owner => access.record.as_ref().map(|kept| to_verification_entry(&access.name, kept)),
            DomainRole::Viewer => None,
        },
        viewers,
        sends_via,
    })
}

fn session_user(req: &HttpRequest) -> anyhow::Result<SignedUser> {
    req.session.user.clone().ok_or_else(|| anyhow::anyhow!("the route runs behind the session gate"))
}

/// A body field as `normalizeDomainName` reads it: anything but a string is no name.
fn name_field(req: &HttpRequest) -> Option<String> {
    req.body_object().and_then(|body| body.get("name")).and_then(Value::as_str).and_then(normalize_domain_name)
}

async fn get_domains(req: &mut HttpRequest) -> anyhow::Result<Reply> {
    let user = session_user(req)?;
    let (access, claims) = tokio::try_join!(list_domain_access(&user.id), list_claims(&user.id))?;
    let mut domains = Vec::with_capacity(access.len());
    for access in &access {
        domains.push(to_domain_entry(access).await?);
    }
    let claims: Vec<DomainClaimEntry> = claims.iter().map(to_claim_entry).collect();
    Ok(ApiResponse::success_with(json!({
        "zone": served_zone(),
        "domains": domains,
        "claims": claims,
        // Whether SMTP can be chosen for a domain's mail.
        "smtpDelivery": DirectDelivery::enabled(),
    }))
    .into())
}

/// Where a domain added here points its MX records: the served zone's most
/// preferred mail servers. Its own route so the domain list, which the whole
/// app reads, doesn't wait on DNS.
async fn get_mail_servers(_req: &mut HttpRequest) -> anyhow::Result<Reply> {
    Ok(mail_servers_response(mail_servers_of(&served_zone()).await).into())
}

/// `MailServersGetResponse`: null when DNS could not be asked.
fn mail_servers_response(mail_servers: Option<Vec<MailServer>>) -> ApiResponse {
    ApiResponse::success_with(json!({ "mailServers": mail_servers }))
}

async fn post_domain(req: &mut HttpRequest) -> anyhow::Result<Reply> {
    let user = session_user(req)?;
    let Some(name) = name_field(req) else {
        return Ok(ApiResponse::failed("Enter a domain name, such as example.com.").into());
    };
    if is_in_served_zone(&name) {
        let zone = served_zone();
        return Ok(ApiResponse::failed(format!(
            "{name} is part of {zone}, which this server assigns to accounts itself."
        ))
        .into());
    }
    if find_domain(&name).await?.is_some_and(|existing| existing.owner_id == user.id) {
        return Ok(ApiResponse::failed(format!("You already own {name}.")).into());
    }
    Ok(match add_claim(&user.id, &name, &new_verification_token()).await? {
        AddClaimResult::AtLimit => ApiResponse::failed(format!(
            "You can have at most {DOMAIN_COUNT_MAX} domains, counting the ones not verified yet."
        )),
        AddClaimResult::Created(claim) | AddClaimResult::Exists(claim) => {
            ApiResponse::success_with(to_claim_entry(&claim))
        }
    }
    .into())
}

async fn post_verify(req: &mut HttpRequest) -> anyhow::Result<Reply> {
    let user = session_user(req)?;
    let name = name_field(req);
    let claim = match &name {
        Some(name) => get_claim(&user.id, name).await?,
        None => None,
    };
    let (Some(name), Some(claim)) = (name, claim) else {
        return Ok(ApiResponse::failed("Add the domain first.").into());
    };

    match check_verification_record(&name, &claim.token).await {
        VerificationCheck::Unavailable => {
            return Ok(ApiResponse::failed("DNS could not be reached. Try again in a minute.").into());
        }
        VerificationCheck::Missing => {
            let VerificationRecord { host, value, .. } = verification_record(&name, &claim.token);
            return Ok(ApiResponse::failed(format!(
                "No TXT record {host} with the value {value} was found yet. DNS changes can take a while to show up."
            ))
            .into());
        }
        VerificationCheck::Found => {}
    }

    match promote_claim(&user.id, &name, &claim.token).await? {
        PromoteClaimResult::Missing => {
            return Ok(ApiResponse::failed("This domain's verification changed. Reload and try again.").into());
        }
        PromoteClaimResult::Verified { previous_owner_id: Some(previous_owner_id) } => {
            logger::info(
                "A verified domain moved to a new owner",
                json!({ "domain": name, "previousOwnerId": previous_owner_id, "ownerId": user.id }),
            );
        }
        PromoteClaimResult::Verified { previous_owner_id: None } => {}
    }
    // Mailgun usually answers in a second or two: wait that long, so the
    // page lists the sending records at once, and let a slow add finish on
    // its own rather than hold the verification.
    let adding = tokio::spawn({
        let name = name.clone();
        async move { add_verified_domain(&MailgunApi::from_env(), &name).await }
    });
    let _ = tokio::time::timeout(MAILGUN_ADD_WAIT, adding).await;
    let Some(access) = get_domain_access(&user.id, &name).await? else {
        return Ok(ApiResponse::failed("This domain could not be read back.").into());
    };
    Ok(ApiResponse::success_with(to_domain_entry(&access).await?).into())
}

async fn delete_domain(req: &mut HttpRequest) -> anyhow::Result<Reply> {
    let user = session_user(req)?;
    let Some(name) = normalize_domain_name(req.param("name")) else {
        return Ok(ApiResponse::failed("Not a domain name.").into());
    };
    if delete_claim(&user.id, &name).await? {
        return Ok(ApiResponse::success().into());
    }
    if is_in_served_zone(&name) {
        return Ok(ApiResponse::failed(format!("{name} is assigned by this server and cannot be removed.")).into());
    }
    if !delete_owned_domain(&user.id, &name).await? {
        return Ok(ApiResponse::failed(format!("You don't own {name}.")).into());
    }
    // Off the answer's path: the domain is gone here whatever Mailgun says.
    tokio::spawn(async move { remove_released_domain(&MailgunApi::from_env(), &name).await });
    Ok(ApiResponse::success().into())
}

/// Looks for the verification record of a domain the user owns and
/// verified, now, as the re-check every few hours does.
async fn post_record_check(req: &mut HttpRequest) -> anyhow::Result<Reply> {
    let user = session_user(req)?;
    let name = name_field(req);
    Ok(check_record(&user.id, name.as_deref(), current_resolver().as_ref(), MailgunApi::from_env()).await?.into())
}

/// [`post_record_check`]'s answer, with these DNS lookups. A domain the check
/// releases is removed from Mailgun off the answer's path, as
/// [`delete_domain`] does.
async fn check_record(
    user_id: &str,
    name: Option<&str>,
    resolver: &dyn DnsResolver,
    mailgun: MailgunApi,
) -> anyhow::Result<ApiResponse> {
    let Some(domain) = owned_domain(user_id, name).await? else {
        return Ok(ApiResponse::failed("You can only check a domain you own."));
    };
    if is_in_served_zone(&domain.name) || domain.verified_at.is_none() {
        return Ok(ApiResponse::failed(format!("{} has no verification record to check.", domain.name)));
    }
    let name = domain.name.clone();
    let changed = || ApiResponse::failed("This domain changed. Reload and try again.");
    Ok(match recheck_domain(resolver, &VerifiedDomain::of(&domain)).await? {
        Recheck::Found => match get_domain_access(user_id, &name).await? {
            Some(access) => ApiResponse::success_with(to_domain_entry(&access).await?),
            None => changed(),
        },
        Recheck::Missing { .. } => match get_domain_access(user_id, &name).await?.and_then(|access| access.record) {
            Some(kept) => {
                let VerificationRecord { host, value, .. } = verification_record(&name, &kept.token);
                ApiResponse::failed(format!(
                    "No TXT record {host} with the value {value} was found. DNS changes can take a while to show up."
                ))
            }
            None => changed(),
        },
        Recheck::Released => {
            let released = name.clone();
            tokio::spawn(async move { remove_released_domain(&mailgun, &released).await });
            ApiResponse::failed(format!(
                "{name}'s verification record was missing for {RECORD_MISSING_DAYS} days, so it is no longer yours."
            ))
        }
        Recheck::Unavailable => ApiResponse::failed("DNS could not be reached. Try again in a minute."),
        Recheck::Moved => changed(),
    })
}

/// The domain named, when the user owns it.
async fn owned_domain(user_id: &str, raw_name: Option<&str>) -> anyhow::Result<Option<DomainAccess>> {
    let Some(name) = raw_name.and_then(normalize_domain_name) else { return Ok(None) };
    Ok(get_domain_access(user_id, &name).await?.filter(|access| access.role == DomainRole::Owner))
}

/// The domain named, when the user owns it and it sends through a Mailgun
/// domain of its own: one outside the served zone, whose names send through
/// the zone's own Mailgun domain. Otherwise the answer that says why.
async fn sending_domain(user_id: &str, raw_name: Option<&str>) -> anyhow::Result<Result<String, ApiResponse>> {
    let Some(domain) = owned_domain(user_id, raw_name).await? else {
        return Ok(Err(ApiResponse::failed("You can only set up sending for a domain you own.")));
    };
    if is_in_served_zone(&domain.name) {
        let zone = served_zone();
        return Ok(Err(ApiResponse::failed(format!(
            "{} sends through {zone}, which this server sets up itself.",
            domain.name
        ))));
    }
    Ok(Ok(domain.name))
}

/// The domain named, when the user owns it and chooses how it sends: one
/// outside the served zone, or the zone itself, whose choice every name
/// under it sends by. Otherwise the answer that says why.
async fn choosing_domain(user_id: &str, raw_name: Option<&str>) -> anyhow::Result<Result<DomainAccess, ApiResponse>> {
    let Some(domain) = owned_domain(user_id, raw_name).await? else {
        return Ok(Err(ApiResponse::failed("You can only choose how a domain you own sends.")));
    };
    let zone = served_zone();
    if is_in_served_zone(&domain.name) && domain.name != zone {
        return Ok(Err(ApiResponse::failed(format!("{} sends as {zone} does, which its owner chooses.", domain.name))));
    }
    Ok(Ok(domain))
}

/// Sets how the domain's mail goes out: `{ name, via }`, `via` being
/// `mailgun` or `smtp`. SMTP only while this server delivers mail itself.
async fn post_sends_via(req: &mut HttpRequest) -> anyhow::Result<Reply> {
    let user = session_user(req)?;
    let via = req.body_object().and_then(|body| body.get("via")).and_then(Value::as_str).and_then(SendsVia::parse);
    let domain = match choosing_domain(&user.id, name_field(req).as_deref()).await? {
        Ok(domain) => domain,
        Err(refusal) => return Ok(refusal.into()),
    };
    let Some(via) = via else {
        return Ok(ApiResponse::failed("Choose Mailgun or SMTP.").into());
    };
    if via == SendsVia::Smtp && !DirectDelivery::enabled() {
        return Ok(ApiResponse::failed(
            "This server doesn't deliver mail itself, so it can only send through Mailgun. \
             Whoever runs it can turn that on with SMTP_FALLBACK.",
        )
        .into());
    }
    if !set_sends_via(&domain.domain_id, &user.id, via).await? {
        return Ok(ApiResponse::failed("This domain's owner changed. Reload and try again.").into());
    }
    logger::info(
        "Chose how a domain sends",
        json!({ "domain": domain.name, "via": via.as_str(), "by": user.username }),
    );
    let Some(access) = get_domain_access(&user.id, &domain.name).await? else {
        return Ok(ApiResponse::failed("This domain could not be read back.").into());
    };
    Ok(ApiResponse::success_with(to_domain_entry(&access).await?).into())
}

/// The page's words for a Mailgun request that failed.
fn mailgun_failure(name: &str, error: &DomainApiError) -> ApiResponse {
    logger::warn_with("A Mailgun domain request failed", json!({ "domain": name }), error);
    if error.is_key_refused() {
        return ApiResponse::failed(
            "This server's Mailgun key can only send mail, so it can't set up sending for your domain. \
             Ask whoever runs this server to use the Mailgun account's primary API key.",
        );
    }
    match error {
        DomainApiError::Refused { status, message } if *status < 500 && *status != 429 => {
            ApiResponse::failed(format!("Mailgun refused {name}: {message}"))
        }
        _ => ApiResponse::failed("Mailgun could not be reached. Try again in a minute."),
    }
}

fn sending_response(name: &str, answer: Result<SendingStatus, DomainApiError>) -> ApiResponse {
    match answer {
        Ok(status) => ApiResponse::success_with(status),
        Err(error) => mailgun_failure(name, &error),
    }
}

/// The domain's sending setup as Mailgun has it. Changes nothing.
async fn get_sending(req: &mut HttpRequest) -> anyhow::Result<Reply> {
    let user = session_user(req)?;
    let name = match sending_domain(&user.id, Some(req.param("name"))).await? {
        Ok(name) => name,
        Err(refusal) => return Ok(refusal.into()),
    };
    Ok(sending_response(&name, MailgunApi::from_env().sending_status(&name).await).into())
}

/// Adds the domain to Mailgun, for one verified before it was added on its
/// own or whose add failed.
async fn post_sending(req: &mut HttpRequest) -> anyhow::Result<Reply> {
    let user = session_user(req)?;
    let name = match sending_domain(&user.id, name_field(req).as_deref()).await? {
        Ok(name) => name,
        Err(refusal) => return Ok(refusal.into()),
    };
    let answer = MailgunApi::from_env().add_domain(&name).await;
    if let Ok(status) = &answer {
        logger::info("Added a domain to Mailgun", json!({ "domain": name, "state": status.state, "by": user.username }));
    }
    Ok(sending_response(&name, answer).into())
}

/// Asks Mailgun to check the domain's sending records now.
async fn post_sending_verify(req: &mut HttpRequest) -> anyhow::Result<Reply> {
    let user = session_user(req)?;
    let name = match sending_domain(&user.id, name_field(req).as_deref()).await? {
        Ok(name) => name,
        Err(refusal) => return Ok(refusal.into()),
    };
    Ok(sending_response(&name, MailgunApi::from_env().verify_domain(&name).await).into())
}

/// What the owner is told when this server is set to deliver mail itself
/// but one of its settings can't be used: a domain set to SMTP sends through
/// Mailgun meanwhile, and one set to Mailgun gets no help when Mailgun won't
/// send for it.
fn direct_unusable(via: SendsVia) -> &'static str {
    match via {
        SendsVia::Smtp => {
            "This server is set to deliver mail itself, but one of its settings can't be used, \
             so it sends through Mailgun for now, and a send Mailgun doesn't take fails. \
             Whoever runs it can find which in the server's log."
        }
        SendsVia::Mailgun => {
            "This server can't deliver this domain's mail itself while one of its settings can't be used, \
             so its mail goes out only once Mailgun sends for it. Whoever runs this server can find which \
             setting in its log."
        }
    }
}

/// The records the domain needs for mail this server delivers itself, when
/// its owner chose SMTP or Mailgun won't send it, each checked in DNS;
/// `null` when this server doesn't deliver mail itself, and a refusal when it
/// is set to but can't.
async fn get_direct(req: &mut HttpRequest) -> anyhow::Result<Reply> {
    let user = session_user(req)?;
    let domain = match choosing_domain(&user.id, Some(req.param("name"))).await? {
        Ok(domain) => domain,
        Err(refusal) => return Ok(refusal.into()),
    };
    let records = match DirectDelivery::from_env().await {
        Ok(Some(direct)) => Some(direct_records(&direct, &domain.name).await),
        Ok(None) => None,
        Err(reason) => {
            logger::error("SMTP_FALLBACK is on but can't be used", json!({ "reason": reason }));
            return Ok(ApiResponse::failed(direct_unusable(domain.sends_via)).into());
        }
    };
    Ok(ApiResponse::success_with(records).into())
}

async fn post_viewer(req: &mut HttpRequest) -> anyhow::Result<Reply> {
    let user = session_user(req)?;
    let field = |name: &str| req.body_object().and_then(|body| body.get(name)).and_then(Value::as_str).map(str::to_string);
    let (name, username) = (field("name"), field("username"));
    let Some(domain) = owned_domain(&user.id, name.as_deref()).await? else {
        return Ok(ApiResponse::failed("You can only share a domain you own.").into());
    };
    let username = username.as_deref().map(crate::js::trim).unwrap_or("").to_string();
    let viewer = if username.is_empty() { None } else { find_user_by_username(&username).await? };
    let viewer = viewer.filter(|viewer| {
        viewer.is_deleted != Some(true) && (viewer.password.is_some() || viewer.auth_sub.is_some())
    });
    let Some(viewer) = viewer else {
        let named = if username.is_empty() { "that" } else { username.as_str() };
        return Ok(ApiResponse::failed(format!("There is no account named {named}.")).into());
    };
    if viewer.user_id == user.id {
        return Ok(ApiResponse::failed("You already own this domain.").into());
    }
    match grant_viewer(&domain.domain_id, &user.id, &viewer.user_id).await? {
        GrantViewerResult::NotOwner => {
            return Ok(ApiResponse::failed("You can only share a domain you own.").into());
        }
        GrantViewerResult::AtLimit => {
            return Ok(
                ApiResponse::failed(format!("A domain can have at most {DOMAIN_VIEWER_COUNT_MAX} viewers.")).into()
            );
        }
        GrantViewerResult::Granted | GrantViewerResult::Exists => {}
    }
    logger::info(
        "Granted the viewer role on a domain",
        json!({ "domain": domain.name, "viewer": viewer.username, "grantedBy": user.username }),
    );
    Ok(ApiResponse::success_with(to_domain_entry(&domain).await?).into())
}

async fn delete_viewer(req: &mut HttpRequest) -> anyhow::Result<Reply> {
    let user = session_user(req)?;
    let Some(domain) = owned_domain(&user.id, Some(req.param("name"))).await? else {
        return Ok(ApiResponse::failed("You can only manage a domain you own.").into());
    };
    if let Some(viewer) = find_user_by_username(req.param("username")).await? {
        revoke_role(&domain.domain_id, &viewer.user_id).await?;
        logger::info(
            "Revoked the viewer role on a domain",
            json!({ "domain": domain.name, "viewer": viewer.username, "revokedBy": user.username }),
        );
    }
    Ok(ApiResponse::success_with(to_domain_entry(&domain).await?).into())
}

fn routes() -> &'static [Route] {
    static ROUTES: OnceLock<Vec<Route>> = OnceLock::new();
    ROUTES.get_or_init(|| {
        vec![
            Route::new("GET", "/", |req| Box::pin(get_domains(req))),
            Route::new("GET", "/mail-servers", |req| Box::pin(get_mail_servers(req))),
            Route::new("POST", "/", |req| Box::pin(post_domain(req))),
            Route::new("POST", "/verify", |req| Box::pin(post_verify(req))),
            Route::new("POST", "/record/check", |req| Box::pin(post_record_check(req))),
            Route::new("GET", "/:name/sending", |req| Box::pin(get_sending(req))),
            Route::new("GET", "/:name/direct", |req| Box::pin(get_direct(req))),
            Route::new("POST", "/sending", |req| Box::pin(post_sending(req))),
            Route::new("POST", "/sending/verify", |req| Box::pin(post_sending_verify(req))),
            Route::new("POST", "/sends-via", |req| Box::pin(post_sends_via(req))),
            Route::new("POST", "/viewers", |req| Box::pin(post_viewer(req))),
            Route::new("DELETE", "/viewers/:name/:username", |req| Box::pin(delete_viewer(req))),
            Route::new("DELETE", "/:name", |req| Box::pin(delete_domain(req))),
        ]
    })
}

/// `/api/domains/*`, with `path` relative to that mount. Every route needs a
/// session.
pub async fn handle_domains(req: &mut HttpRequest, path: &str) -> anyhow::Result<Option<Response>> {
    if let Some(denied) = auth_required(req) {
        return Ok(Some(denied));
    }
    dispatch(routes(), req, path).await
}

#[cfg(test)]
mod tests {
    use super::*;

    mod record_check {
        use std::time::Duration;

        use futures_util::future::BoxFuture;
        use hoie_database_client::Update;

        use super::*;
        use crate::domain_recheck::tests::{mailgun_answering, missing_for, new_user, proved, row, Txt};
        use crate::domains::DnsLookupError;
        use crate::postgres::pool::test_database;
        use crate::postgres::repositories::domains::{assign_domain, find_domain};
        use crate::postgres::schema::{self, INDEX_DOMAINS_NAME};
        use crate::postgres::{pool, Executor};
        use hoie_database_client::KeyRange;

        fn answer(response: ApiResponse) -> Value {
            serde_json::to_value(response).unwrap()
        }

        /// DNS that, while it is asked, sees the domain proved by someone
        /// else with a record of their own.
        struct MovedMeanwhile {
            name: &'static str,
            to: String,
        }

        impl DnsResolver for MovedMeanwhile {
            fn resolve_txt<'a>(&'a self, _host: &'a str) -> BoxFuture<'a, Result<Vec<Vec<String>>, DnsLookupError>> {
                Box::pin(async move {
                    let domains = schema::table("domains");
                    let update = domains.assign(
                        Update::table("domains").index(INDEX_DOMAINS_NAME, KeyRange::eq([self.name])),
                        &[("user_id", self.to.as_str().into()), ("token", "theirs".into())],
                    );
                    pool().update(update).await.unwrap();
                    Err(DnsLookupError::NoRecord)
                })
            }

            fn resolve_mx<'a>(&'a self, _host: &'a str) -> BoxFuture<'a, Result<Vec<(u16, String)>, DnsLookupError>> {
                Box::pin(async { Err(DnsLookupError::NoRecord) })
            }
        }

        #[test]
        fn answers_each_thing_a_look_can_find() {
            test_database::run(async {
                if !test_database::ready().await {
                    return;
                }
                let (mailgun, _) = mailgun_answering(true).await;
                let owner = new_user("route-check-owner").await;
                let name = "route.recheck.test";
                proved(&owner, name, "route-token").await;
                let dns = Txt::default();
                let check = |dns: &'static dyn DnsResolver| {
                    let (owner, mailgun) = (owner.clone(), mailgun.clone());
                    async move { answer(check_record(&owner, Some(name), dns, mailgun).await.unwrap()) }
                };
                let dns: &'static Txt = Box::leak(Box::new(dns));

                dns.set(name, Err(DnsLookupError::Unavailable));
                assert_eq!(
                    check(dns).await,
                    json!({ "status": "failed", "message": "DNS could not be reached. Try again in a minute." })
                );

                dns.set(name, Err(DnsLookupError::NoRecord));
                assert_eq!(
                    check(dns).await,
                    json!({
                        "status": "failed",
                        "message": "No TXT record _mail-verification.route.recheck.test with the value mail-verification=route-token was found. DNS changes can take a while to show up.",
                    })
                );
                let missing_since = row(name).await.unwrap().opt_text("record_missing_since").expect("dated");

                dns.values(name, &["route-token"]);
                let found = check(dns).await;
                assert_eq!(found["status"], "success");
                assert_eq!(found["body"]["name"], name);
                assert_eq!(found["body"]["role"], "owner");
                let verification = &found["body"]["verification"];
                assert_eq!(verification["record"]["value"], "mail-verification=route-token");
                assert_eq!((verification["missingSince"].clone(), verification["releaseAt"].clone()), (Value::Null, Value::Null));
                assert_ne!(verification["checkedAt"], Value::Null);
                assert_ne!(Some(missing_since), row(name).await.unwrap().opt_text("record_missing_since"));
            })
        }

        #[test]
        fn a_domain_moved_meanwhile_is_reported_as_changed() {
            test_database::run(async {
                if !test_database::ready().await {
                    return;
                }
                let (mailgun, _) = mailgun_answering(true).await;
                let owner = new_user("route-moved-owner").await;
                let next = new_user("route-moved-next").await;
                let name = "route-moved.recheck.test";
                proved(&owner, name, "route-moved-token").await;
                let dns = MovedMeanwhile { name, to: next.clone() };
                assert_eq!(
                    answer(check_record(&owner, Some(name), &dns, mailgun).await.unwrap()),
                    json!({ "status": "failed", "message": "This domain changed. Reload and try again." })
                );
                assert_eq!(row(name).await.unwrap().text("user_id"), next);
            })
        }

        #[test]
        fn a_release_answers_at_once_and_leaves_mailgun_to_finish_on_its_own() {
            test_database::run(async {
                if !test_database::ready().await {
                    return;
                }
                // Mailgun takes the request and never answers it.
                let (mailgun, calls) = mailgun_answering(false).await;
                let owner = new_user("route-release-owner").await;
                let name = "route-release.recheck.test";
                proved(&owner, name, "route-release-token").await;
                missing_for(name, RECORD_MISSING_DAYS + 1).await;
                let dns = Txt::default();
                let answered = tokio::time::timeout(Duration::from_secs(5), check_record(&owner, Some(name), &dns, mailgun))
                    .await
                    .expect("the answer does not wait on Mailgun")
                    .unwrap();
                assert_eq!(
                    answer(answered),
                    json!({
                        "status": "failed",
                        "message": "route-release.recheck.test's verification record was missing for 14 days, so it is no longer yours.",
                    })
                );
                assert!(find_domain(name).await.unwrap().is_none());
                let removal = format!("DELETE /v3/domains/{name}");
                for _ in 0..50 {
                    if calls.lock().unwrap().contains(&removal) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                assert_eq!(*calls.lock().unwrap(), [removal], "Mailgun is still asked to remove it");
            })
        }

        #[test]
        fn only_a_verified_domain_of_ones_own_is_checked() {
            test_database::run(async {
                if !test_database::ready().await {
                    return;
                }
                let (mailgun, calls) = mailgun_answering(true).await;
                let owner = new_user("route-refuse-owner").await;
                let stranger = new_user("route-refuse-stranger").await;
                let name = "route-refuse.recheck.test";
                proved(&owner, name, "route-refuse-token").await;
                assert!(assign_domain(&owner, "route-assigned.recheck.test").await.unwrap());
                let dns = Txt::default();
                let refusal = |message: &str| json!({ "status": "failed", "message": message });
                let check = |user: &str, name: Option<&'static str>| {
                    let (user, mailgun) = (user.to_string(), mailgun.clone());
                    let dns = &dns;
                    async move { answer(check_record(&user, name, dns, mailgun).await.unwrap()) }
                };
                assert_eq!(check(&stranger, Some(name)).await, refusal("You can only check a domain you own."));
                assert_eq!(check(&owner, None).await, refusal("You can only check a domain you own."));
                assert_eq!(
                    check(&owner, Some("route-assigned.recheck.test")).await,
                    refusal("route-assigned.recheck.test has no verification record to check.")
                );
                assert_eq!(row(name).await.unwrap().opt_text("record_missing_since"), None, "nothing was looked at");
                assert!(calls.lock().unwrap().is_empty());
            })
        }
    }

    #[test]
    fn unusable_settings_are_worded_for_how_the_domain_sends() {
        assert!(direct_unusable(SendsVia::Smtp).contains("sends through Mailgun for now, and a send Mailgun doesn't take fails"));
        assert!(direct_unusable(SendsVia::Mailgun).contains("goes out only once Mailgun sends for it"));
        assert!(!direct_unusable(SendsVia::Mailgun).contains("sends through Mailgun for now"));
    }

    #[test]
    fn mail_servers_are_routed() {
        let routed = routes().iter().filter(|route| route.matches("GET", "/mail-servers").unwrap().is_some()).count();
        assert_eq!(routed, 1);
    }

    #[test]
    fn each_sending_request_reaches_its_own_route() {
        let routed = |method: &str, path: &str| {
            routes().iter().filter_map(|route| route.matches(method, path).unwrap().map(|_| route.path)).collect::<Vec<_>>()
        };
        assert_eq!(routed("GET", "/example.org/sending"), ["/:name/sending"]);
        assert_eq!(routed("GET", "/example.org/direct"), ["/:name/direct"]);
        assert_eq!(routed("POST", "/sending"), ["/sending"]);
        assert_eq!(routed("POST", "/sending/verify"), ["/sending/verify"]);
        assert_eq!(routed("POST", "/verify"), ["/verify"]);
        assert_eq!(routed("POST", "/record/check"), ["/record/check"]);
        assert_eq!(routed("POST", "/sends-via"), ["/sends-via"]);
    }

    #[test]
    fn a_failed_mailgun_request_is_worded_for_the_domains_owner() {
        let message = |error: DomainApiError| {
            serde_json::to_value(mailgun_failure("example.org", &error)).unwrap()["message"].as_str().unwrap().to_string()
        };
        let refused = |status: u16, text: &str| DomainApiError::Refused { status, message: text.into() };
        let key_refused = "This server's Mailgun key can only send mail, so it can't set up sending for your domain. \
                           Ask whoever runs this server to use the Mailgun account's primary API key.";
        assert_eq!(message(refused(401, "Invalid private key")), key_refused);
        assert_eq!(message(refused(403, "Forbidden")), key_refused);
        assert_eq!(
            message(refused(403, "Domain example.org can't be created. Domains limit of 1 has been exceeded for the account")),
            "Mailgun refused example.org: Domain example.org can't be created. Domains limit of 1 has been exceeded for the account"
        );
        assert_eq!(
            message(refused(400, "You have reached the domain limit of your plan")),
            "Mailgun refused example.org: You have reached the domain limit of your plan"
        );
        let unreachable = "Mailgun could not be reached. Try again in a minute.";
        assert_eq!(message(refused(429, "Too many requests")), unreachable);
        assert_eq!(message(refused(502, "Bad Gateway")), unreachable);
        assert_eq!(message(DomainApiError::Unreachable("connection refused".into())), unreachable);
    }

    #[test]
    fn mail_servers_serialize_as_the_client_reads_them() {
        let body = |mail_servers| serde_json::to_value(mail_servers_response(mail_servers)).unwrap();
        let found = vec![MailServer { priority: 10, host: "mail.example.com".into() }];
        assert_eq!(
            body(Some(found)),
            json!({ "status": "success", "body": { "mailServers": [{ "priority": 10, "host": "mail.example.com" }] } })
        );
        assert_eq!(body(Some(vec![])), json!({ "status": "success", "body": { "mailServers": [] } }));
        assert_eq!(body(None), json!({ "status": "success", "body": { "mailServers": null } }));
    }

    #[test]
    fn entries_serialize_as_the_client_reads_them() {
        let owned = DomainEntry {
            name: "example.org".into(),
            role: "owner",
            owner: "alice".into(),
            managed_by_server: false,
            verified_at: None,
            viewers: Some(vec!["bob".into()]),
            sends_via: Some("smtp"),
            verification: None,
        };
        assert_eq!(
            serde_json::to_value(&owned).unwrap(),
            json!({ "name": "example.org", "role": "owner", "owner": "alice", "managedByServer": false, "verifiedAt": null, "viewers": ["bob"], "sendsVia": "smtp" })
        );
        let viewed = DomainEntry { role: "viewer", viewers: None, sends_via: None, ..owned.clone() };
        let viewed = serde_json::to_value(&viewed).unwrap();
        assert!(viewed.get("viewers").is_none());
        assert!(viewed.get("sendsVia").is_none());
        let kept = KeptRecord {
            token: "tok".into(),
            checked_at: Some("2026-03-02T00:00:00.000Z".into()),
            missing_since: Some("2026-03-01T10:00:00.000Z".into()),
        };
        let verified = DomainEntry {
            verified_at: Some("2026-01-01T00:00:00.000Z".into()),
            verification: Some(to_verification_entry("example.org", &kept)),
            ..owned
        };
        assert_eq!(
            serde_json::to_value(&verified).unwrap()["verification"],
            json!({
                "record": { "type": "TXT", "host": "_mail-verification.example.org", "value": "mail-verification=tok" },
                "checkedAt": "2026-03-02T00:00:00.000Z",
                "missingSince": "2026-03-01T10:00:00.000Z",
                "releaseAt": "2026-03-15T10:00:00.000Z",
            })
        );
        let in_place = to_verification_entry("example.org", &KeptRecord { missing_since: None, ..kept });
        assert_eq!((in_place.missing_since, in_place.release_at), (None, None));
        let claim = to_claim_entry(&DomainClaim {
            name: "example.info".into(),
            token: "tok".into(),
            created_at: "2026-01-01T00:00:00.000Z".into(),
        });
        assert_eq!(
            serde_json::to_value(&claim).unwrap(),
            json!({
                "name": "example.info",
                "record": { "type": "TXT", "host": "_mail-verification.example.info", "value": "mail-verification=tok" },
                "createdAt": "2026-01-01T00:00:00.000Z",
            })
        );
    }
}
