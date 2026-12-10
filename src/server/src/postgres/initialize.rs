//! Boot-time database work: check `DATABASE_URL`, wait for the database,
//! bring the schema to what this code expects, and bring the domain rows up
//! to date.

use std::time::Duration;

use anyhow::{bail, Result};
use serde_json::json;

use super::migration::migrate;
use super::pool::{configure_pool, pool};
use super::repositories::domains::{backfill_account_domains, find_domain};
use super::repositories::mails::inbox_filing::backfill_inbox_filing;
use super::repositories::users::find_user_by_username;
use crate::util::get_domain;
use crate::{env, logger};

/// The app version the login route reports. The web client clears its
/// caches when it changes; it is not the schema's version.
pub const VERSION: &str = "1";

/// Waits for the database to answer: 30 tries, 2 seconds apart.
pub async fn database_is_available() -> Result<()> {
    const MAX_RETRIES: u32 = 30;
    for attempt in 1..=MAX_RETRIES {
        match pool().ping().await {
            Ok(()) => {
                logger::info("Database connection established.", json!({}));
                return Ok(());
            }
            Err(error) => {
                logger::info(format!("Database connection attempt {attempt}/{MAX_RETRIES} failed: {error}"), json!({}));
                if attempt == MAX_RETRIES {
                    bail!("Failed to connect to the database after maximum retries");
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }
    unreachable!("the loop returns or bails")
}

/// Refuses a missing or unusable `DATABASE_URL`, waits for the database,
/// and creates the tables, columns and indexes it lacks.
pub async fn initialize_database() -> Result<()> {
    configure_pool()?;
    logger::info("Database initialization started.", json!({}));
    database_is_available().await?;
    let migration = match migrate().await {
        Ok(migration) => migration,
        Err(error) => {
            logger::error_with("Failed to bring the schema up to date", json!({}), &format!("{error:#}"));
            return Err(error.context("Failed to set up the database tables."));
        }
    };
    for line in &migration.added {
        logger::info(format!("[Migration] {line}"), json!({}));
    }
    for warning in &migration.warnings {
        logger::warn(format!("[Migration] {warning}"), json!({}));
    }
    logger::info("Database tables created/verified successfully.", json!({}));
    Ok(())
}

/// Brings the domain rows to what this version expects, at every boot and
/// before every `mail-server user` command. No account is created here: an
/// operator creates accounts with `mail-server user`, or single sign-on does.
///
/// Every boot gives each account that has none its own name under the served
/// zone (idempotent; a taken name stays with its owner), and warns while no
/// account owns the zone itself, whose mail is refused until one does.
pub async fn initialize_domains() -> Result<()> {
    let zone = get_domain().to_lowercase();

    if env::non_empty("EMAIL_DOMAIN").is_none() {
        logger::warn(
            "[CONFIG WARNING] EMAIL_DOMAIN is not set. Defaulting to 'mydomain'.\n  Accounts receive mail at <username>.<EMAIL_DOMAIN>, so set EMAIL_DOMAIN=yourdomain.com\n  in your .env file to receive mail.",
            json!({}),
        );
    }

    let backfilled = backfill_account_domains(&zone).await?;
    if backfilled > 0 {
        logger::info(
            "Gave accounts their own domain under the served zone.",
            json!({ "backfilled": backfilled }),
        );
    }

    if find_domain(&zone).await?.is_none() {
        logger::warn(
            format!(
                "[CONFIG WARNING] No account owns {zone}, so mail to *@{zone} is refused.\n  Give it to an account with: mail-server user add-domain <username> {zone}\n  (in development: bun --env-file=.env.local run user add-domain <username> {zone})"
            ),
            json!({}),
        );
    }
    Ok(())
}

/// Files into INBOX the mail users sent to their own addresses before a send
/// filed it there (`inbox_filing`), at every boot before the servers open, so
/// a client finds it there from its first session. Idempotent: what is filed
/// is passed over. A failure is logged and the boot goes on: the mail stays
/// in Sent, and the next boot files it.
pub async fn initialize_inbox_filing() {
    match backfill_inbox_filing().await {
        Ok(0) => {}
        Ok(filed) => logger::info("Filed the mail sent to oneself into INBOX.", json!({ "filed": filed })),
        Err(error) => logger::error_with(
            "Failed to file the mail sent to oneself into INBOX",
            json!({}),
            &format!("{error:#}"),
        ),
    }
}

/// Whether an account with this username exists, registered or not.
pub async fn username_exists(username: &str) -> Result<bool> {
    Ok(find_user_by_username(username).await?.is_some())
}
