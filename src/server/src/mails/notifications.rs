//! Unread counts behind push notifications.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use hoie_database_client::{col, count, max, val, KeyRange, Query};
use serde_json::json;

use crate::logger;
use crate::models::SignedUser;
use crate::postgres::schema::{self, INDEX_MAILS_USER_SENT_UID};
use crate::postgres::{pool, Executor};

/// How many unread mails a user has, and when the newest mail arrived.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BadgeCount {
    pub count: i64,
    pub latest: Option<DateTime<Utc>>,
}

/// The unread-count query for `user_ids`, deduplicated so one user's mails
/// are never counted twice.
fn unread_notifications_query(user_ids: &[String]) -> Query {
    let mails = schema::table("mails");
    // Each user's mail that is not sent, one range per distinct user: a range
    // given twice would count its mails twice.
    let mut users = Vec::new();
    for user_id in user_ids {
        let user = mails.value("user_id", user_id);
        if !users.contains(&user) {
            users.push(user);
        }
    }
    let ranges = users.into_iter().map(|user| KeyRange::eq([val(user), val(false)]));
    Query::table("mails")
        .index_ranges(INDEX_MAILS_USER_SENT_UID, ranges)
        .filter(col("is_spam").eq(false))
        .filter(col("expunged").eq(false))
        .filter(col("draft").eq(false))
        .group_by([col("user_id")])
        .select("user_id", col("user_id"))
        .select("unread_count", count().filter(col("read").eq(false)))
        .select("latest", max(col("ingested")))
}

/// Unread counts by user id. Drafts, sent mail and spam do not ring the
/// badge. A database fault reads as "nothing unread" and is logged.
pub async fn get_unread_notifications(user_ids: &[String]) -> HashMap<String, BadgeCount> {
    if user_ids.is_empty() {
        return HashMap::new();
    }
    let query = unread_notifications_query(user_ids);
    match pool().rows(query).await {
        Ok(rows) => rows
            .iter()
            .map(|row| {
                (row.text("user_id"), BadgeCount { count: row.i64("unread_count"), latest: row.opt_time("latest") })
            })
            .collect(),
        Err(error) => {
            logger::error_with("Failed to get unread notifications", json!({}), &error);
            HashMap::new()
        }
    }
}

/// Unread counts by username; a user with no mail has a count of zero.
pub async fn get_notifications(users: &[SignedUser]) -> HashMap<String, BadgeCount> {
    let ids: Vec<String> = users.iter().map(|user| user.id.clone()).collect();
    let mut raw = get_unread_notifications(&ids).await;
    users
        .iter()
        .map(|user| (user.username.clone(), raw.remove(&user.id).unwrap_or_default()))
        .collect()
}

#[cfg(test)]
mod tests {
    use hoie_database_client::Access;

    use super::*;

    #[test]
    fn dates_the_newest_mail_by_insert_only_ingest_time() {
        let u1 = "11111111-1111-4111-8111-111111111111".to_string();
        let u2 = "22222222-2222-4222-8222-222222222222".to_string();
        let query = unread_notifications_query(&[u1.clone(), u2.clone(), u1.clone()]);

        let latest = query.select.iter().find(|select| select.name == "latest").expect("selects latest");
        assert_eq!(latest.expr, max(col("ingested")));

        let mails = schema::table("mails");
        assert_eq!(
            query.access,
            Access::Index {
                index: INDEX_MAILS_USER_SENT_UID.to_string(),
                ranges: vec![
                    KeyRange::eq([val(mails.value("user_id", &u1)), val(false)]),
                    KeyRange::eq([val(mails.value("user_id", &u2)), val(false)]),
                ],
                reverse: false,
            }
        );
        assert_eq!(
            query.filter,
            Some(col("is_spam").eq(false).and(col("expunged").eq(false)).and(col("draft").eq(false)))
        );
    }
}
