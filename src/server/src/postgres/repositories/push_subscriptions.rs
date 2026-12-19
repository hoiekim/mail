//! The `push_subscriptions` table. Every function absorbs a database fault
//! into its "nothing happened" result.

use chrono::{DateTime, Utc};
use hoie_database_client::{col, now, Delete, KeyRange, Query, Update};
use serde_json::json;

use crate::models::SignedUser;
use crate::postgres::schema::{self, INDEX_PUSH_SUBSCRIPTIONS_USER};
use crate::postgres::{pool, DbError, Executor, Param};
use crate::push_validation::PushSubscription;
use crate::{js, logger};

/// A stored subscription joined with the user it belongs to.
#[derive(Debug, Clone)]
pub struct ComputedPushSubscription {
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
    pub push_subscription_id: String,
    pub username: String,
    pub last_notified: Option<DateTime<Utc>>,
    pub updated: Option<DateTime<Utc>>,
}

fn absorbed<T>(what: &str, fallback: T, result: Result<T, DbError>) -> T {
    result.unwrap_or_else(|error| {
        logger::error_with(what, json!({}), &error);
        fallback
    })
}

/// Stores a subscription and returns its new id.
pub async fn store_subscription(user_id: &str, subscription: &PushSubscription) -> Option<String> {
    let id = uuid::Uuid::new_v4().to_string();
    let insert = schema::table("push_subscriptions")
        .insert(&[
            ("push_subscription_id", Param::from(&id)),
            ("user_id", Param::from(user_id)),
            ("endpoint", Param::from(&subscription.endpoint)),
            ("keys_p256dh", Param::from(&subscription.p256dh)),
            ("keys_auth", Param::from(&subscription.auth)),
            ("last_notified", Param::from(js::now_iso())),
        ])
        .set("updated", now())
        .returning(["push_subscription_id"]);
    let result = pool().first(insert).await.map(|row| row.map(|row| row.text("push_subscription_id")));
    absorbed("Failed to store push subscription", None, result)
}

pub async fn delete_subscription(push_subscription_id: &str) -> bool {
    let subscriptions = schema::table("push_subscriptions");
    let delete = Delete::from("push_subscriptions").key(subscriptions.key([push_subscription_id]));
    let result = pool().delete(delete).await.map(|result| result.any());
    absorbed("Failed to delete push subscription", false, result)
}

/// Deletes the subscription only when it belongs to `user_id`.
pub async fn delete_subscription_for_user(push_subscription_id: &str, user_id: &str) -> bool {
    let subscriptions = schema::table("push_subscriptions");
    let delete = Delete::from("push_subscriptions")
        .key(subscriptions.key([push_subscription_id]))
        .filter(subscriptions.eq("user_id", user_id));
    let result = pool().delete(delete).await.map(|result| result.any());
    absorbed("Failed to delete push subscription", false, result)
}

/// Deletes subscriptions not refreshed for a week and returns how many.
pub async fn clean_subscriptions() -> u64 {
    let cutoff = js::iso_from_ms(js::now_ms() - 7 * 24 * 60 * 60 * 1000);
    let subscriptions = schema::table("push_subscriptions");
    // No index serves `updated`: the sweep reads the whole table, as it did.
    let stale = Query::table("push_subscriptions").whole().filter(col("updated").lt(subscriptions.val("updated", cutoff)));
    let result = pool().delete_unindexed(Delete::rows(stale)).await.map(|result| result.row_count.unwrap_or(0));
    absorbed("Failed to clean push subscriptions", 0, result)
}

pub async fn get_subscriptions(users: &[SignedUser]) -> Vec<ComputedPushSubscription> {
    if users.is_empty() {
        return Vec::new();
    }
    let subscriptions = schema::table("push_subscriptions");
    // One range per distinct user: a range given twice reads its rows twice.
    let mut user_ids = Vec::new();
    for user in users {
        let user_id = subscriptions.value("user_id", &user.id);
        if !user_ids.contains(&user_id) {
            user_ids.push(user_id);
        }
    }
    let query = Query::table("push_subscriptions")
        .index_ranges(INDEX_PUSH_SUBSCRIPTIONS_USER, user_ids.into_iter().map(|user_id| KeyRange::eq([user_id])));
    let result = pool().rows(query).await.map(|rows| {
        rows.iter()
            .filter_map(|row| {
                let user = users.iter().find(|user| user.id == row.text("user_id"))?;
                Some(ComputedPushSubscription {
                    endpoint: row.text("endpoint"),
                    p256dh: row.text("keys_p256dh"),
                    auth: row.text("keys_auth"),
                    push_subscription_id: row.text("push_subscription_id"),
                    username: user.username.clone(),
                    last_notified: row.opt_time("last_notified"),
                    updated: row.opt_time("updated"),
                })
            })
            .collect()
    });
    absorbed("Failed to get push subscriptions", Vec::new(), result)
}

/// Marks the caller's subscription as still in use: moves `updated`, the
/// column the weekly sweep reads, to now. `false` for an unknown id or one
/// that belongs to someone else.
pub async fn refresh_subscription(push_subscription_id: &str, user_id: &str) -> bool {
    let subscriptions = schema::table("push_subscriptions");
    let update = Update::table("push_subscriptions")
        .key(subscriptions.key([push_subscription_id]))
        .filter(subscriptions.eq("user_id", user_id))
        .set("updated", now());
    let result = pool().update(update).await.map(|result| result.any());
    absorbed("Failed to refresh push subscription", false, result)
}

pub async fn update_last_notified(push_subscription_id: &str) -> bool {
    let subscriptions = schema::table("push_subscriptions");
    let update = subscriptions
        .assign(
            Update::table("push_subscriptions").key(subscriptions.key([push_subscription_id])),
            &[("last_notified", Param::from(js::now_iso()))],
        )
        .set("updated", now());
    let result = pool().update(update).await.map(|result| result.any());
    absorbed("Failed to update last notified", false, result)
}
