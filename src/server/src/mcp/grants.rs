//! What a connector grant made through single sign-on keeps from the
//! provider, and its re-check.
//!
//! Allowing a connector while single sign-on is on sends the browser through
//! a sign-in at the provider made for that grant alone
//! (`oauth::authorize_decision`, then `oauth::finish_sso_consent`). The
//! provider's session id and refresh token from that sign-in are kept in a
//! `sessions` row of the connector's own, whose id starts with
//! [`CONNECTOR_SESSION_PREFIX`] and which the grant's tokens name. The row is
//! never a browser's: the session store refuses it to a cookie, and the
//! browser's own session is left as it was.
//!
//! Every use of the grant's tokens reads the row, and holds it to the same
//! rules a web session from single sign-on is held to
//! (`sso::session::enforce_sso_session`):
//!
//! - once its re-check is due, ten minutes after the last, the refresh token
//!   is refreshed with the provider first. A refused token ends the grant; an
//!   unreachable provider leaves it serving until the re-check is
//!   [`MAX_RECHECK_DELAY_MS`] late;
//! - the provider's `session.ended` event deletes the row with the browser
//!   sessions of the same provider session, and the account events delete
//!   every row of the account, so the grant ends at its next use;
//! - the row expires when the grant does, and the hourly sweep of expired
//!   sessions removes it.
//!
//! Using one refresh token twice can make a rotating provider refuse it, so
//! the re-checks of one grant are made one at a time in this process, and a
//! refusal is only believed once the stored token is still the one refused.

use std::future::Future;
use std::sync::LazyLock;

use anyhow::Result;
use chrono::{DateTime, TimeZone, Utc};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::auth_client::AuthError;
use crate::logger;
use crate::models::{RuntimeCookie, RuntimeSession, SignedUser, SsoSession};
use crate::postgres::repositories::sessions::{
    delete_session, search_session, update_session, update_session_auth, update_session_expiry,
    CONNECTOR_SESSION_PREFIX,
};
use crate::sso::session::{MAX_RECHECK_DELAY_MS, RECHECK_INTERVAL_MS};
use crate::sso::Sso;

use super::token::random_id;

fn time_at(ms: i64) -> DateTime<Utc> {
    Utc.timestamp_millis_opt(ms).single().unwrap_or_default()
}

/// A new id for a grant's row.
pub fn new_grant_id() -> String {
    format!("{CONNECTOR_SESSION_PREFIX}{}", random_id())
}

/// Whether `id` names a connector grant's row. Tokens name nothing else.
pub fn is_grant_id(id: &str) -> bool {
    id.starts_with(CONNECTOR_SESSION_PREFIX) && id.len() > CONNECTOR_SESSION_PREFIX.len()
}

/// What a grant's row holds.
#[derive(Debug, Clone, PartialEq)]
pub struct GrantRow {
    pub user_id: String,
    /// `None` on a row that lost its provider fields; such a grant has ended.
    pub auth: Option<SsoSession>,
    pub expires: Option<DateTime<Utc>>,
}

/// Where grant rows are kept. The database's `sessions` table, or a map in tests.
pub trait GrantStore: Sync {
    fn load(&self, id: &str) -> impl Future<Output = Result<Option<GrantRow>>> + Send;
    /// Writes the row's provider fields. `false` when the row is gone.
    fn save_auth(&self, id: &str, auth: &SsoSession) -> impl Future<Output = Result<bool>> + Send;
    fn delete(&self, id: &str) -> impl Future<Output = Result<()>> + Send;
}

/// The provider's side of a re-check: a refresh, and the refresh token it
/// rotated to, if any.
pub trait Refresher: Sync {
    fn refresh(&self, refresh_token: &str) -> impl Future<Output = Result<Option<String>, AuthError>> + Send;
}

impl Refresher for Sso {
    async fn refresh(&self, refresh_token: &str) -> Result<Option<String>, AuthError> {
        Ok(self.client.refresh(refresh_token).await?.refresh_token)
    }
}

/// The `sessions` table.
#[derive(Debug, Clone, Copy, Default)]
pub struct SessionsTable;

impl GrantStore for SessionsTable {
    async fn load(&self, id: &str) -> Result<Option<GrantRow>> {
        let Some(model) = search_session(id).await? else {
            return Ok(None);
        };
        let auth = match (model.auth_sid, model.auth_recheck_at) {
            (Some(sid), Some(recheck_at)) if !sid.is_empty() => {
                Some(SsoSession { sid, refresh_token: model.auth_refresh_token, recheck_at })
            }
            _ => None,
        };
        Ok(Some(GrantRow { user_id: model.session_user_id, auth, expires: model.cookie_expires }))
    }

    async fn save_auth(&self, id: &str, auth: &SsoSession) -> Result<bool> {
        Ok(update_session_auth(id, auth).await?)
    }

    async fn delete(&self, id: &str) -> Result<()> {
        delete_session(id).await?;
        Ok(())
    }
}

/// Stores the row of a grant about to be offered as a code: `user`, as the
/// provider sign-in found the account, and what that sign-in gave. It
/// expires with the code; redeeming the code moves its expiry to the grant's
/// end ([`extend_grant`]), so a code never redeemed leaves nothing behind.
pub async fn store_grant(id: &str, user: &SignedUser, auth: &SsoSession, expires_ms: i64) -> Result<()> {
    let cookie = RuntimeCookie {
        original_max_age: None,
        max_age: None,
        signed: None,
        expires: Some(time_at(expires_ms)),
        http_only: None,
        path: None,
        domain: None,
        secure: None,
        same_site: None,
    };
    let session = RuntimeSession { user: user.clone(), cookie, auth: Some(auth.clone()) };
    update_session(id, &session).await?;
    Ok(())
}

/// Moves a grant's row to expire when the grant ends. `false` when the row is gone.
pub async fn extend_grant(id: &str, end_ms: i64) -> Result<bool> {
    Ok(update_session_expiry(id, time_at(end_ms)).await?)
}

/// The re-checks of one grant are made one at a time: they share a lock,
/// one of a fixed set picked by the grant's id.
static RECHECK_LOCKS: LazyLock<Vec<tokio::sync::Mutex<()>>> =
    LazyLock::new(|| (0..64).map(|_| tokio::sync::Mutex::new(())).collect());

fn recheck_lock(id: &str) -> &'static tokio::sync::Mutex<()> {
    let digest = Sha256::digest(id.as_bytes());
    &RECHECK_LOCKS[usize::from(digest[0]) % RECHECK_LOCKS.len()]
}

async fn end_grant<S: GrantStore>(store: &S, id: &str, user_id: &str, reason: &str) -> Result<bool> {
    logger::info("Ended a connector grant", json!({ "component": "mcp", "reason": reason, "userId": user_id }));
    store.delete(id).await?;
    Ok(false)
}

/// Whether the grant whose row is `id`, issued to `user_id`, still holds,
/// re-checking it with the provider first when that is due. `sso` is `None`
/// while single sign-on is off, which ends every such grant. `Err` is a
/// fault of the store; the request fails with it.
pub async fn check_grant_at<S: GrantStore, R: Refresher>(
    store: &S,
    sso: Option<&R>,
    id: &str,
    user_id: &str,
    now: i64,
) -> Result<bool> {
    if !is_grant_id(id) {
        return Ok(false);
    }
    let Some(row) = store.load(id).await? else {
        return Ok(false);
    };
    if row.user_id != user_id {
        return Ok(false);
    }
    if row.expires.is_none_or(|expires| expires.timestamp_millis() <= now) {
        return end_grant(store, id, user_id, "the grant has expired").await;
    }
    let Some(auth) = row.auth else {
        return end_grant(store, id, user_id, "the grant keeps nothing from the provider").await;
    };
    let Some(sso) = sso else {
        return end_grant(store, id, user_id, "single sign-on is off").await;
    };
    if auth.recheck_at.timestamp_millis() > now {
        return Ok(true);
    }

    let _one_at_a_time = recheck_lock(id).lock().await;
    // Another request may have made the re-check while this one waited.
    let Some(auth) = store.load(id).await?.filter(|row| row.user_id == user_id).and_then(|row| row.auth) else {
        return Ok(false);
    };
    let recheck_at = auth.recheck_at.timestamp_millis();
    if recheck_at > now {
        return Ok(true);
    }
    let Some(refresh_token) = auth.refresh_token.clone().filter(|token| !token.is_empty()) else {
        return end_grant(store, id, user_id, "no refresh token to re-check access with").await;
    };

    match sso.refresh(&refresh_token).await {
        Ok(rotated) => {
            let refresh_token = rotated.filter(|token| !token.is_empty()).unwrap_or(refresh_token);
            let auth = SsoSession {
                sid: auth.sid,
                refresh_token: Some(refresh_token),
                recheck_at: time_at(now + RECHECK_INTERVAL_MS),
            };
            // The row may have been deleted while the provider answered (a
            // `session.ended`, or the account revoked): the grant is over.
            store.save_auth(id, &auth).await
        }
        Err(AuthError::InvalidGrant(_)) => {
            // Another copy of the server may have rotated the token meanwhile.
            let stored = store.load(id).await?.and_then(|row| row.auth).and_then(|auth| auth.refresh_token);
            if stored.is_some_and(|stored| stored != refresh_token) {
                return Ok(true);
            }
            end_grant(store, id, user_id, "the provider refused the grant").await
        }
        Err(error) => {
            if now > recheck_at + MAX_RECHECK_DELAY_MS {
                return end_grant(store, id, user_id, "access could not be re-checked for too long").await;
            }
            // As `sso::session::enforce_sso_session` logs the same failure.
            if error.is_unavailable() {
                logger::warn(
                    "Could not re-check a connector grant's access; serving it meanwhile",
                    json!({ "component": "mcp", "userId": user_id, "reason": error.to_string() }),
                );
            } else {
                logger::error_with(
                    "Re-checking a connector grant's access failed; serving it meanwhile",
                    json!({ "component": "mcp", "userId": user_id }),
                    &error,
                );
            }
            Ok(true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    const NOW: i64 = 1_800_000_000_000;
    const ID: &str = "connector:abc";

    #[derive(Default)]
    struct MemoryStore {
        rows: Mutex<HashMap<String, GrantRow>>,
    }

    impl MemoryStore {
        fn with(row: GrantRow) -> MemoryStore {
            let store = MemoryStore::default();
            store.rows.lock().unwrap().insert(ID.into(), row);
            store
        }

        fn row(&self) -> Option<GrantRow> {
            self.rows.lock().unwrap().get(ID).cloned()
        }
    }

    impl GrantStore for MemoryStore {
        async fn load(&self, id: &str) -> Result<Option<GrantRow>> {
            Ok(self.rows.lock().unwrap().get(id).cloned())
        }

        async fn save_auth(&self, id: &str, auth: &SsoSession) -> Result<bool> {
            Ok(match self.rows.lock().unwrap().get_mut(id) {
                Some(row) => {
                    row.auth = Some(auth.clone());
                    true
                }
                None => false,
            })
        }

        async fn delete(&self, id: &str) -> Result<()> {
            self.rows.lock().unwrap().remove(id);
            Ok(())
        }
    }

    /// Answers every refresh with `answer`, counting them. `rotate_stored`
    /// stands for another server process that rotates the stored token
    /// while this one's refresh is on its way.
    struct Provider<'a> {
        answer: Result<Option<String>, AuthError>,
        calls: Mutex<Vec<String>>,
        rotate_stored: Option<&'a MemoryStore>,
        /// Stands for a `session.ended` that deletes the row mid-refresh.
        delete_stored: Option<&'a MemoryStore>,
    }

    impl<'a> Provider<'a> {
        fn answering(answer: Result<Option<String>, AuthError>) -> Provider<'a> {
            Provider { answer, calls: Mutex::new(Vec::new()), rotate_stored: None, delete_stored: None }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Refresher for Provider<'_> {
        async fn refresh(&self, refresh_token: &str) -> Result<Option<String>, AuthError> {
            self.calls.lock().unwrap().push(refresh_token.to_string());
            if let Some(store) = self.rotate_stored {
                let mut auth = store.row().unwrap().auth.unwrap();
                auth.refresh_token = Some("rotated-elsewhere".into());
                store.save_auth(ID, &auth).await.unwrap();
            }
            if let Some(store) = self.delete_stored {
                store.delete(ID).await.unwrap();
            }
            self.answer.clone()
        }
    }

    fn row(recheck_in_ms: i64) -> GrantRow {
        GrantRow {
            user_id: "u1".into(),
            auth: Some(SsoSession {
                sid: "ses_1".into(),
                refresh_token: Some("rt1".into()),
                recheck_at: time_at(NOW + recheck_in_ms),
            }),
            expires: Some(time_at(NOW + 24 * 60 * 60 * 1000)),
        }
    }

    async fn check(store: &MemoryStore, provider: Option<&Provider<'_>>) -> bool {
        check_grant_at(store, provider, ID, "u1", NOW).await.unwrap()
    }

    #[tokio::test]
    async fn a_grant_whose_recheck_is_not_due_costs_no_refresh() {
        let store = MemoryStore::with(row(60_000));
        let provider = Provider::answering(Ok(None));
        assert!(check(&store, Some(&provider)).await);
        assert_eq!(provider.calls(), Vec::<String>::new());
        assert_eq!(store.row(), Some(row(60_000)));
    }

    #[tokio::test]
    async fn a_due_recheck_refreshes_and_moves_ten_minutes_on() {
        let store = MemoryStore::with(row(-1));
        let provider = Provider::answering(Ok(Some("rt2".into())));
        assert!(check(&store, Some(&provider)).await);
        assert_eq!(provider.calls(), vec!["rt1".to_string()]);
        let auth = store.row().unwrap().auth.unwrap();
        assert_eq!(auth.refresh_token.as_deref(), Some("rt2"));
        assert_eq!(auth.recheck_at, time_at(NOW + RECHECK_INTERVAL_MS));
        assert_eq!(auth.sid, "ses_1");

        // A provider that does not rotate leaves the token as it was.
        let store = MemoryStore::with(row(-1));
        assert!(check(&store, Some(&Provider::answering(Ok(None)))).await);
        assert_eq!(store.row().unwrap().auth.unwrap().refresh_token.as_deref(), Some("rt1"));
    }

    #[tokio::test]
    async fn a_grant_deleted_while_its_refresh_was_answered_has_ended() {
        let store = MemoryStore::with(row(-1));
        let mut provider = Provider::answering(Ok(Some("rt2".into())));
        provider.delete_stored = Some(&store);
        assert!(!check(&store, Some(&provider)).await);
        assert_eq!(store.row(), None);
    }

    #[tokio::test]
    async fn a_refused_refresh_ends_the_grant() {
        let store = MemoryStore::with(row(-1));
        let provider = Provider::answering(Err(AuthError::InvalidGrant("revoked".into())));
        assert!(!check(&store, Some(&provider)).await);
        assert_eq!(store.row(), None);
    }

    #[tokio::test]
    async fn a_refusal_of_a_token_rotated_elsewhere_meanwhile_does_not_end_the_grant() {
        let store = MemoryStore::with(row(-1));
        let mut provider = Provider::answering(Err(AuthError::InvalidGrant("reused".into())));
        provider.rotate_stored = Some(&store);
        assert!(check(&store, Some(&provider)).await);
        assert_eq!(store.row().unwrap().auth.unwrap().refresh_token.as_deref(), Some("rotated-elsewhere"));
    }

    #[tokio::test]
    async fn an_unreachable_provider_is_waited_out_for_an_hour_only() {
        let unavailable = || Provider::answering(Err(AuthError::Unavailable("down".into())));
        let store = MemoryStore::with(row(-MAX_RECHECK_DELAY_MS));
        assert!(check(&store, Some(&unavailable())).await);
        assert_eq!(store.row(), Some(row(-MAX_RECHECK_DELAY_MS)));

        let store = MemoryStore::with(row(-MAX_RECHECK_DELAY_MS - 1));
        assert!(!check(&store, Some(&unavailable())).await);
        assert_eq!(store.row(), None);
    }

    #[tokio::test]
    async fn a_grant_ends_without_single_sign_on_a_refresh_token_or_time_left() {
        let store = MemoryStore::with(row(60_000));
        assert!(!check(&store, None).await);
        assert_eq!(store.row(), None);

        let mut no_token = row(-1);
        no_token.auth.as_mut().unwrap().refresh_token = None;
        let store = MemoryStore::with(no_token);
        let provider = Provider::answering(Ok(None));
        assert!(!check(&store, Some(&provider)).await);
        assert_eq!(provider.calls(), Vec::<String>::new());
        assert_eq!(store.row(), None);

        let mut expired = row(60_000);
        expired.expires = Some(time_at(NOW));
        let store = MemoryStore::with(expired);
        assert!(!check(&store, Some(&Provider::answering(Ok(None)))).await);
        assert_eq!(store.row(), None);
    }

    #[tokio::test]
    async fn a_missing_row_another_users_row_or_a_foreign_id_does_not_hold() {
        let provider = Provider::answering(Ok(None));
        assert!(!check(&MemoryStore::default(), Some(&provider)).await);

        let store = MemoryStore::with(row(60_000));
        assert!(!check_grant_at(&store, Some(&provider), ID, "u2", NOW).await.unwrap());
        // Not deleted: the row is not that user's to end.
        assert_eq!(store.row(), Some(row(60_000)));

        // A browser session's id is never a grant's.
        assert!(!check_grant_at(&store, Some(&provider), "abc", "u1", NOW).await.unwrap());
        assert!(!check_grant_at(&store, Some(&provider), CONNECTOR_SESSION_PREFIX, "u1", NOW).await.unwrap());
        assert!(is_grant_id(&new_grant_id()));
    }
}
