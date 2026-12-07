//! Password accounts managed from the command line, for a server that runs
//! without single sign-on: `mail-server user …` (see [`command`]). Nothing
//! seeds an account at boot; the operator creates the first one, and any
//! other, here.

pub mod command;
mod password_input;

use std::future::Future;

use anyhow::{bail, Result};

use crate::domains::{account_domain, normalize_domain_name};
use crate::js;
use crate::postgres::repositories::domains::assign_domain;
use crate::postgres::repositories::sessions::delete_sessions_for_user;
use crate::postgres::repositories::users::{find_user_by_username, rotate_user_password, write_user, WriteUser};
use crate::users::is_valid_email;
use crate::util::is_routable_username;
use crate::verify_password::hash_password;

/// Shortest password the commands accept, in UTF-16 code units.
const MIN_PASSWORD_LENGTH: usize = 8;

/// The reads and writes the commands make, so their rules run without a database.
trait UserAdminStore {
    /// `(user_id, username)` of the account with this username, an unfinished
    /// sign-up included.
    fn find_user(&self, username: &str) -> impl Future<Output = Result<Option<(String, String)>>>;
    /// Creates an account from the plain-text `password`; its id.
    fn create_user(&self, username: &str, password: &str, email: &str) -> impl Future<Output = Result<Option<String>>>;
    /// True when `name` now belongs to `user_id`.
    fn assign_domain(&self, user_id: &str, name: &str) -> impl Future<Output = Result<bool>>;
    fn delete_sessions(&self, user_id: &str) -> impl Future<Output = Result<u64>>;
    /// Stores `password_hash` and moves the credential generation; `None`
    /// when the row is gone.
    fn rotate_password(&self, user_id: &str, username: &str, password_hash: &str)
        -> impl Future<Output = Result<Option<i64>>>;
}

struct PostgresUserAdminStore;

impl UserAdminStore for PostgresUserAdminStore {
    async fn find_user(&self, username: &str) -> Result<Option<(String, String)>> {
        Ok(find_user_by_username(username).await?.map(|user| (user.user_id, user.username)))
    }

    async fn create_user(&self, username: &str, password: &str, email: &str) -> Result<Option<String>> {
        write_user(WriteUser {
            username: username.to_string(),
            password: Some(password.to_string()),
            email: Some(email.to_string()),
            ..Default::default()
        })
        .await
    }

    async fn assign_domain(&self, user_id: &str, name: &str) -> Result<bool> {
        Ok(assign_domain(user_id, name).await?)
    }

    async fn delete_sessions(&self, user_id: &str) -> Result<u64> {
        Ok(delete_sessions_for_user(user_id).await?)
    }

    async fn rotate_password(&self, user_id: &str, username: &str, password_hash: &str) -> Result<Option<i64>> {
        Ok(rotate_user_password(user_id, password_hash, username, None, None).await?)
    }
}

fn check_password(password: &str) -> Result<()> {
    if js::utf16_len(password) < MIN_PASSWORD_LENGTH {
        bail!("The password must be at least {MIN_PASSWORD_LENGTH} characters.");
    }
    Ok(())
}

/// What `create` is asked for.
struct NewAccount<'a> {
    username: &'a str,
    password: &'a str,
    /// Where password resets go. Default: the account's own mailbox.
    email: Option<&'a str>,
    /// Domains to give the account besides its own name under the served
    /// zone, without a DNS check: the operator vouches for them. For example
    /// the bare served domain, for the account that receives `*@<EMAIL_DOMAIN>`.
    domains: &'a [String],
}

#[derive(Debug, PartialEq)]
struct CreatedAccount {
    username: String,
    email: String,
    domains: Vec<String>,
}

/// Creates an account that signs in with a password, and gives it its own
/// name under the served zone plus the domains asked for. Refuses a username
/// that cannot be a mailbox name, one that is taken, and a domain someone else
/// owns; the account is created before a taken domain is found, and stays.
async fn create_user(store: &impl UserAdminStore, input: NewAccount<'_>) -> Result<CreatedAccount> {
    let username = js::trim(input.username);
    if !is_routable_username(username) {
        bail!("The username must be one lower-case DNS label: letters, digits and hyphens.");
    }
    check_password(input.password)?;

    let own = account_domain(username);
    let email = match input.email.map(js::trim).filter(|email| !email.is_empty()) {
        Some(email) => email.to_string(),
        None => format!("{username}@{own}"),
    };
    if !is_valid_email(&email) {
        bail!("{email} is not an email address.");
    }

    let mut extra: Vec<String> = Vec::new();
    for raw in input.domains {
        let Some(name) = normalize_domain_name(raw) else {
            bail!("{raw} is not a domain name.");
        };
        if name != own && !extra.contains(&name) {
            extra.push(name);
        }
    }

    if store.find_user(username).await?.is_some() {
        bail!("An account named {username} already exists.");
    }
    let Some(user_id) = store.create_user(username, input.password, &email).await? else {
        bail!("The account could not be created.");
    };

    let mut domains = Vec::new();
    let mut taken = Vec::new();
    for name in std::iter::once(own).chain(extra) {
        if store.assign_domain(&user_id, &name).await? {
            domains.push(name);
        } else {
            taken.push(name);
        }
    }
    if !taken.is_empty() {
        bail!("{username} was created, but {} already belong to another account.", taken.join(", "));
    }
    Ok(CreatedAccount { username: username.to_string(), email, domains })
}

/// Stores a new digest for the account, the recovery path for a lost
/// password. Its web sessions are deleted first and the credential generation
/// moves with the digest, so everything signed in with the old password has
/// to sign in again; mail apps lose their sign-in at their next command.
async fn replace_password(store: &impl UserAdminStore, username: &str, password: &str) -> Result<()> {
    let Some((user_id, stored_username)) = store.find_user(js::trim(username)).await? else {
        bail!("There is no account named {username}.");
    };
    // Hashed before the delete, to keep a bcrypt round out of the window in
    // which the sessions are gone and the old digest still verifies.
    let password_hash = hash_password(password).await;
    store.delete_sessions(&user_id).await?;
    if store.rotate_password(&user_id, &stored_username, &password_hash).await?.is_none() {
        bail!("There is no account named {username}.");
    }
    Ok(())
}

/// Replaces an account's password.
async fn set_password(store: &impl UserAdminStore, username: &str, password: &str) -> Result<()> {
    check_password(password)?;
    replace_password(store, username, password).await
}

/// Ends an account's password sign-in: its password becomes one that exists
/// nowhere. The account and its mail stay; `set-password` brings it back.
/// (This is how the read-only `admin-ro` login an earlier version seeded is
/// retired.)
async fn disable_user(store: &impl UserAdminStore, username: &str) -> Result<()> {
    let secret: [u8; 32] = rand::random();
    replace_password(store, username, &hex::encode(secret)).await
}

/// Gives an existing account a domain without a DNS check, as `create` does
/// for a new one. Refuses a domain someone else owns. The name as stored.
async fn add_domain(store: &impl UserAdminStore, username: &str, raw_domain: &str) -> Result<String> {
    let Some(name) = normalize_domain_name(raw_domain) else {
        bail!("{raw_domain} is not a domain name.");
    };
    let Some((user_id, _)) = store.find_user(js::trim(username)).await? else {
        bail!("There is no account named {username}.");
    };
    if !store.assign_domain(&user_id, &name).await? {
        bail!("{name} already belongs to another account.");
    }
    Ok(name)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use super::*;
    use crate::verify_password::verify_password;

    /// The accounts and domain rows the commands touch, in memory, with the
    /// same conditional writes, and every write in the order it was made.
    #[derive(Default)]
    struct MemoryStore {
        users: Mutex<HashMap<String, (String, String)>>,
        domains: Mutex<HashMap<String, String>>,
        writes: Mutex<Vec<String>>,
        hashes: Mutex<Vec<String>>,
    }

    impl MemoryStore {
        fn give(&self, name: &str, user_id: &str) {
            self.domains.lock().unwrap().insert(name.into(), user_id.into());
        }

        fn owner_of(&self, name: &str) -> Option<String> {
            self.domains.lock().unwrap().get(name).cloned()
        }

        fn writes(&self) -> Vec<String> {
            self.writes.lock().unwrap().clone()
        }

        fn last_hash(&self) -> String {
            self.hashes.lock().unwrap().last().cloned().expect("a password was rotated")
        }
    }

    impl UserAdminStore for MemoryStore {
        async fn find_user(&self, username: &str) -> Result<Option<(String, String)>> {
            Ok(self.users.lock().unwrap().get(username).map(|(id, _)| (id.clone(), username.to_string())))
        }

        async fn create_user(&self, username: &str, password: &str, email: &str) -> Result<Option<String>> {
            let user_id = format!("u-{username}");
            self.users.lock().unwrap().insert(username.into(), (user_id.clone(), email.into()));
            self.writes.lock().unwrap().push(format!("create {username} {password} {email}"));
            Ok(Some(user_id))
        }

        async fn assign_domain(&self, user_id: &str, name: &str) -> Result<bool> {
            let mut domains = self.domains.lock().unwrap();
            let owner = domains.entry(name.to_string()).or_insert_with(|| user_id.to_string());
            Ok(owner == user_id)
        }

        async fn delete_sessions(&self, user_id: &str) -> Result<u64> {
            self.writes.lock().unwrap().push(format!("delete sessions of {user_id}"));
            Ok(1)
        }

        async fn rotate_password(&self, user_id: &str, username: &str, password_hash: &str) -> Result<Option<i64>> {
            self.writes.lock().unwrap().push(format!("rotate {user_id} {username}"));
            self.hashes.lock().unwrap().push(password_hash.into());
            Ok(Some(2))
        }
    }

    fn account<'a>(username: &'a str, password: &'a str) -> NewAccount<'a> {
        NewAccount { username, password, email: None, domains: &[] }
    }

    async fn refusal<T: std::fmt::Debug>(outcome: impl Future<Output = Result<T>>) -> String {
        outcome.await.expect_err("the command is refused").to_string()
    }

    #[tokio::test]
    async fn create_makes_a_password_account_that_owns_its_own_name_under_the_zone() {
        let store = MemoryStore::default();
        let created = create_user(&store, account("alice", "long-enough")).await.unwrap();

        let own = account_domain("alice");
        assert_eq!(
            created,
            CreatedAccount {
                username: "alice".into(),
                email: format!("alice@{own}"),
                domains: vec![own.clone()],
            }
        );
        // The password goes to the store as given; the store hashes it.
        assert_eq!(store.writes(), [format!("create alice long-enough alice@{own}")]);
        assert_eq!(store.owner_of(&own).as_deref(), Some("u-alice"));
    }

    #[tokio::test]
    async fn create_gives_the_account_the_domains_asked_for_such_as_the_bare_zone() {
        let store = MemoryStore::default();
        let domains = ["Example.com".to_string(), "example.org".into(), account_domain("ALICE"), "example.com.".into()];
        let input =
            NewAccount { email: Some(" alice@example.org "), domains: &domains, ..account(" alice ", "long-enough") };

        let created = create_user(&store, input).await.unwrap();

        assert_eq!(created.username, "alice");
        assert_eq!(created.email, "alice@example.org");
        assert_eq!(created.domains, [account_domain("alice"), "example.com".into(), "example.org".into()]);
    }

    #[tokio::test]
    async fn create_falls_back_to_the_own_mailbox_for_a_blank_email() {
        let store = MemoryStore::default();
        let input = NewAccount { email: Some("  "), ..account("alice", "long-enough") };
        let created = create_user(&store, input).await.unwrap();
        assert_eq!(created.email, format!("alice@{}", account_domain("alice")));
    }

    #[tokio::test]
    async fn create_refuses_an_unroutable_or_taken_username_a_short_password_and_a_bad_address() {
        let store = MemoryStore::default();
        create_user(&store, account("alice", "long-enough")).await.unwrap();
        let not_a_label = "The username must be one lower-case DNS label: letters, digits and hyphens.";
        let not_a_domain = ["not a domain".to_string()];
        let cases = [
            (account("Alice", "long-enough"), not_a_label.to_string()),
            (account("al_ice", "long-enough"), not_a_label.into()),
            (account("", "long-enough"), not_a_label.into()),
            (account("alice", "long-enough"), "An account named alice already exists.".into()),
            (account("bob", "short"), "The password must be at least 8 characters.".into()),
            // Eight bytes, seven UTF-16 code units.
            (account("bob", "pässwrd"), "The password must be at least 8 characters.".into()),
            (
                NewAccount { email: Some("not an address"), ..account("bob", "long-enough") },
                "not an address is not an email address.".into(),
            ),
            (
                NewAccount { domains: &not_a_domain, ..account("bob", "long-enough") },
                "not a domain is not a domain name.".into(),
            ),
        ];
        for (input, message) in cases {
            assert_eq!(refusal(create_user(&store, input)).await, message);
        }
        assert_eq!(store.users.lock().unwrap().keys().collect::<Vec<_>>(), ["alice"]);
    }

    #[tokio::test]
    async fn create_counts_a_password_in_utf16_code_units() {
        let store = MemoryStore::default();
        // Seven characters, eight UTF-16 code units.
        assert!(create_user(&store, account("bob", "pässw😀d")).await.is_ok());
    }

    #[tokio::test]
    async fn create_says_which_domains_already_belong_to_someone_else() {
        let store = MemoryStore::default();
        store.give("example.org", "u-someone");
        store.give("example.net", "u-someone");
        let domains = ["example.org".to_string(), "example.com".into(), "example.net".into()];
        let input = NewAccount { domains: &domains, ..account("alice", "long-enough") };

        assert_eq!(
            refusal(create_user(&store, input)).await,
            "alice was created, but example.org, example.net already belong to another account."
        );
        assert_eq!(store.owner_of("example.org").as_deref(), Some("u-someone"));
        assert_eq!(store.owner_of("example.com").as_deref(), Some("u-alice"));
    }

    #[tokio::test]
    async fn set_password_deletes_the_sessions_and_then_rotates_the_password() {
        let store = MemoryStore::default();
        create_user(&store, account("alice", "long-enough")).await.unwrap();

        set_password(&store, " alice ", "another-one").await.unwrap();

        assert_eq!(store.writes()[1..], ["delete sessions of u-alice", "rotate u-alice alice"]);
        let hash = store.last_hash();
        assert!(hash.starts_with("$2b$10$"));
        assert!(verify_password(Some("another-one"), Some(&hash)).await);
    }

    #[tokio::test]
    async fn set_password_refuses_a_missing_account_and_a_short_password() {
        let store = MemoryStore::default();
        assert_eq!(refusal(set_password(&store, "nobody", "long-enough")).await, "There is no account named nobody.");
        create_user(&store, account("alice", "long-enough")).await.unwrap();
        assert_eq!(
            refusal(set_password(&store, "alice", "short")).await,
            "The password must be at least 8 characters."
        );
        assert_eq!(store.writes().len(), 1);
    }

    #[tokio::test]
    async fn add_domain_gives_an_existing_account_a_domain_nobody_owns() {
        let store = MemoryStore::default();
        create_user(&store, account("alice", "long-enough")).await.unwrap();
        assert_eq!(add_domain(&store, "alice", " Example.NET. ").await.unwrap(), "example.net");
        assert_eq!(add_domain(&store, "alice", "example.net").await.unwrap(), "example.net");
        assert_eq!(store.owner_of("example.net").as_deref(), Some("u-alice"));
    }

    #[tokio::test]
    async fn add_domain_refuses_a_domain_someone_else_owns_a_missing_account_and_a_bad_name() {
        let store = MemoryStore::default();
        create_user(&store, account("alice", "long-enough")).await.unwrap();
        store.give("example.net", "u-someone");
        assert_eq!(
            refusal(add_domain(&store, "alice", "example.net")).await,
            "example.net already belongs to another account."
        );
        assert_eq!(refusal(add_domain(&store, "nobody", "example.org")).await, "There is no account named nobody.");
        // The name is checked before the account.
        assert_eq!(refusal(add_domain(&store, "nobody", "localhost")).await, "localhost is not a domain name.");
        assert_eq!(store.owner_of("example.org"), None);
    }

    #[tokio::test]
    async fn disable_replaces_the_password_with_one_nobody_knows_and_ends_the_sessions() {
        let store = MemoryStore::default();
        create_user(&store, account("admin-ro", "long-enough")).await.unwrap();

        disable_user(&store, "admin-ro").await.unwrap();

        assert_eq!(store.writes()[1..], ["delete sessions of u-admin-ro", "rotate u-admin-ro admin-ro"]);
        let hash = store.last_hash();
        assert!(hash.starts_with("$2b$10$"));
        assert!(!verify_password(Some("long-enough"), Some(&hash)).await);
        disable_user(&store, "admin-ro").await.unwrap();
        assert_ne!(store.last_hash(), hash);
    }

    #[tokio::test]
    async fn disable_refuses_a_missing_account() {
        let store = MemoryStore::default();
        assert_eq!(refusal(disable_user(&store, "nobody")).await, "There is no account named nobody.");
        assert!(store.writes().is_empty());
    }
}
