//! Bounded sign-in attempt limiter for `POST /api/v1/auth/login`.
//!
//! # Why
//! Local sign-in is the only unauthenticated endpoint that runs a password
//! hash and writes an audit row. Without a bound both costs are
//! attacker-controlled: one client can spend arbitrary Argon2 CPU per second
//! and grow the sign-in trail without limit.
//!
//! # Buckets
//! Every attempt is counted in three independent fixed windows by one Redis
//! script, so the decision is atomic and a burst cannot race past it:
//! - the account identifier, which bounds guesses against a single account;
//! - the reported client address, which bounds one source spraying accounts;
//! - one process-wide total, which bounds a source that rotates addresses.
//!
//! The account and global buckets never read a request header. The client
//! address comes from `X-Real-IP`, which the bundled edge overwrites with the
//! peer address ([`client_address`]); a caller that reaches the API directly can
//! forge that header, which is exactly why it only narrows traffic and never
//! lifts the other two bounds.
//!
//! # Keys
//! Keys hold a SHA-256 digest of the identifier and the address, never the
//! values themselves, so a Redis dump or a `KEYS` scan exposes no usernames,
//! e-mail addresses or client addresses. The same script that creates a key
//! also sets its window TTL, so no bucket outlives its window.
//!
//! # Counting
//! An attempt is counted before the password is verified, so parallel requests
//! cannot overshoot the bound. A successful sign-in releases its own slots
//! again ([`release_attempt`]): the windows count failures, so an operator is
//! not locked out by their own successful logins. A failed release leaves the
//! counters slightly high, which only tightens the bound.
//!
//! # Failure
//! A Redis error propagates and the caller refuses the sign-in: the credential
//! check does not run without a working limiter.

use std::net::IpAddr;

use axum::http::HeaderMap;
use redis::aio::ConnectionManager;
use sha2::{Digest, Sha256};

use piping_inventory_domain::errors::AppError;

/// Failed attempts one account identifier may accumulate inside its window.
pub const ACCOUNT_ATTEMPT_LIMIT: i64 = 10;
/// Account window length in seconds.
pub const ACCOUNT_WINDOW_SECONDS: i64 = 900;
/// Failed attempts one reported client address may accumulate inside its window.
pub const CLIENT_ATTEMPT_LIMIT: i64 = 100;
/// Client window length in seconds.
pub const CLIENT_WINDOW_SECONDS: i64 = 300;
/// Failed attempts the whole endpoint may accumulate inside its window.
pub const GLOBAL_ATTEMPT_LIMIT: i64 = 300;
/// Global window length in seconds.
pub const GLOBAL_WINDOW_SECONDS: i64 = 300;

const ATTEMPT_KEY_PREFIX: &str = "auth:login_attempts:v1";
const CLIENT_ADDRESS_HEADER: &str = "x-real-ip";
const CLIENT_ADDRESS_MAX_LENGTH: usize = 64;
const UNKNOWN_CLIENT_ADDRESS: &str = "unknown";
/// One message for every exhausted bucket: naming the bucket would tell an
/// unauthenticated caller which bound they hit and whether an account exists.
const TOO_MANY_ATTEMPTS_MESSAGE: &str = "Too many sign-in attempts. Try again later.";

/// Counts one attempt in each bucket and returns the three counters.
///
/// `EXPIRE` runs only on the first increment, and inside the same script as
/// that increment, so a bucket always carries a bounded TTL and an interrupted
/// connection cannot leave a persistent key behind.
const RECORD_ATTEMPT_SCRIPT: &str = r"
    local current_global = tonumber(redis.call('get', KEYS[3]) or '0')
    if current_global >= tonumber(ARGV[4]) then
        return {0, 0, current_global + 1}
    end
    local global = redis.call('incr', KEYS[3])
    if global == 1 then redis.call('expire', KEYS[3], ARGV[3]) end
    local account = redis.call('incr', KEYS[1])
    if account == 1 then redis.call('expire', KEYS[1], ARGV[1]) end
    local client = redis.call('incr', KEYS[2])
    if client == 1 then redis.call('expire', KEYS[2], ARGV[2]) end
    return {account, client, global}
";

/// Returns one slot in each bucket and drops a bucket that reached zero, so a
/// released key does not linger without a meaningful count.
const RELEASE_ATTEMPT_SCRIPT: &str = r"
    for index = 1, 3 do
        local remaining = redis.call('decr', KEYS[index])
        if remaining <= 0 then redis.call('del', KEYS[index]) end
    end
    return 1
";

/// The three buckets one sign-in attempt is counted in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginAttemptKeys {
    account: String,
    client: String,
    global: String,
}

impl LoginAttemptKeys {
    /// Derives the buckets for one attempt.
    ///
    /// The identifier is trimmed and case-folded because the user lookup that
    /// follows is case-insensitive: `Admin` and `admin` must share one bound.
    #[must_use]
    pub fn for_request(identifier: &str, client_address: Option<&str>) -> Self {
        let normalized_identifier = identifier.trim().to_lowercase();
        Self {
            account: format!(
                "{ATTEMPT_KEY_PREFIX}:account:{}",
                digest(&normalized_identifier)
            ),
            client: format!(
                "{ATTEMPT_KEY_PREFIX}:client:{}",
                digest(client_address.unwrap_or(UNKNOWN_CLIENT_ADDRESS))
            ),
            global: format!("{ATTEMPT_KEY_PREFIX}:global"),
        }
    }

    fn keys(&self) -> [&str; 3] {
        [&self.account, &self.client, &self.global]
    }
}

/// Canonical client address for the client bucket, or `None` when the request
/// carries no usable address.
///
/// Only `X-Real-IP` is read: the bundled edge overwrites it with the peer
/// address for every proxied request, so a forged value from the browser is
/// discarded there. A value that is absent, over-long or not an IP literal is
/// treated as unknown and shares one bucket instead of being trusted.
#[must_use]
pub fn client_address(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(CLIENT_ADDRESS_HEADER)?.to_str().ok()?;
    let candidate = raw.trim();
    if candidate.is_empty() || candidate.len() > CLIENT_ADDRESS_MAX_LENGTH {
        return None;
    }
    candidate
        .parse::<IpAddr>()
        .ok()
        .map(|address| address.to_string())
}

/// Counts one attempt and refuses it once any bucket is exhausted.
///
/// Counting happens before the password check, so concurrent requests cannot
/// each pass a stale "under the limit" reading.
pub async fn record_attempt(
    redis: &mut ConnectionManager,
    keys: &LoginAttemptKeys,
) -> Result<(), AppError> {
    let [account_key, client_key, global_key] = keys.keys();
    let counts: Vec<i64> = redis::Script::new(RECORD_ATTEMPT_SCRIPT)
        .key(account_key)
        .key(client_key)
        .key(global_key)
        .arg(ACCOUNT_WINDOW_SECONDS)
        .arg(CLIENT_WINDOW_SECONDS)
        .arg(GLOBAL_WINDOW_SECONDS)
        .arg(GLOBAL_ATTEMPT_LIMIT)
        .invoke_async(redis)
        .await?;

    let [account, client, global] = counts.as_slice() else {
        return Err(AppError::Internal(
            "Sign-in limiter returned the wrong number of counters".to_string(),
        ));
    };

    if *account > ACCOUNT_ATTEMPT_LIMIT
        || *client > CLIENT_ATTEMPT_LIMIT
        || *global > GLOBAL_ATTEMPT_LIMIT
    {
        return Err(AppError::TooManyRequests(
            TOO_MANY_ATTEMPTS_MESSAGE.to_string(),
        ));
    }

    Ok(())
}

/// Releases the slots an attempt took, now that its password matched.
pub async fn release_attempt(
    redis: &mut ConnectionManager,
    keys: &LoginAttemptKeys,
) -> Result<(), AppError> {
    let [account_key, client_key, global_key] = keys.keys();
    redis::Script::new(RELEASE_ATTEMPT_SCRIPT)
        .key(account_key)
        .key(client_key)
        .key(global_key)
        .invoke_async::<i64>(redis)
        .await?;
    Ok(())
}

fn digest(value: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(value.as_bytes());
    hex::encode(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use axum::http::{HeaderMap, HeaderValue};

    use super::{
        ACCOUNT_ATTEMPT_LIMIT, GLOBAL_ATTEMPT_LIMIT, LoginAttemptKeys, client_address, digest,
    };

    #[tokio::test]
    #[ignore = "requires an explicitly configured loopback Redis fixture"]
    async fn exhausted_global_budget_does_not_allocate_attacker_chosen_buckets()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let configured = std::env::var("PIPING_REDIS__URL")?;
        let url = url::Url::parse(&configured)?;
        assert_eq!(url.host_str(), Some("127.0.0.1"));
        let mut redis =
            redis::aio::ConnectionManager::new(redis::Client::open(configured)?).await?;
        let prefix = format!("pip637-login-bound:{}", uuid::Uuid::now_v7());
        let keys = LoginAttemptKeys {
            account: format!("{prefix}:account"),
            client: format!("{prefix}:client"),
            global: format!("{prefix}:global"),
        };
        let _: () = redis::cmd("SET")
            .arg(&keys.global)
            .arg(GLOBAL_ATTEMPT_LIMIT)
            .arg("EX")
            .arg(60)
            .query_async(&mut redis)
            .await?;
        let result = super::record_attempt(&mut redis, &keys).await;
        let allocated: i64 = redis::cmd("EXISTS")
            .arg(&keys.account)
            .arg(&keys.client)
            .query_async(&mut redis)
            .await?;
        let _: i64 = redis::cmd("DEL")
            .arg(keys.keys().as_slice())
            .query_async(&mut redis)
            .await?;
        assert!(matches!(
            result,
            Err(piping_inventory_domain::errors::AppError::TooManyRequests(
                _
            ))
        ));
        assert_eq!(allocated, 0);
        Ok(())
    }

    fn headers_with(name: &'static str, value: &'static str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(name, HeaderValue::from_static(value));
        headers
    }

    #[test]
    fn identical_identifiers_share_one_account_bucket_regardless_of_case_or_padding() {
        let lower = LoginAttemptKeys::for_request("admin@example.test", None);
        let padded = LoginAttemptKeys::for_request("  ADMIN@Example.Test ", None);

        assert_eq!(lower, padded);
    }

    #[test]
    fn different_identifiers_use_different_account_buckets() {
        let first = LoginAttemptKeys::for_request("one@example.test", None);
        let second = LoginAttemptKeys::for_request("two@example.test", None);

        assert_ne!(first, second);
    }

    #[test]
    fn keys_never_contain_the_identifier_or_the_client_address() {
        let keys = LoginAttemptKeys::for_request("secret-user@example.test", Some("203.0.113.7"));

        for key in [&keys.account, &keys.client, &keys.global] {
            assert!(
                !key.contains("secret-user") && !key.contains("203.0.113.7"),
                "sign-in limiter keys must not carry identifiers or addresses: {key}"
            );
        }
        assert!(keys.account.contains(&digest("secret-user@example.test")));
        assert!(keys.client.contains(&digest("203.0.113.7")));
    }

    #[test]
    fn a_forged_address_moves_only_the_client_bucket() {
        let forged = LoginAttemptKeys::for_request("admin@example.test", Some("198.51.100.9"));
        let honest = LoginAttemptKeys::for_request("admin@example.test", Some("203.0.113.7"));

        assert_eq!(
            forged.account, honest.account,
            "the account bound must not depend on any request header"
        );
        assert_eq!(
            forged.global, honest.global,
            "the global bound must not depend on any request header"
        );
        assert_ne!(
            forged.client, honest.client,
            "a rotated address only spends a different client bucket"
        );
    }

    #[test]
    fn client_address_accepts_only_ip_literals() {
        assert_eq!(
            client_address(&headers_with("x-real-ip", "203.0.113.7")).as_deref(),
            Some("203.0.113.7")
        );
        assert_eq!(
            client_address(&headers_with("x-real-ip", "not-an-address")),
            None
        );
        assert_eq!(client_address(&HeaderMap::new()), None);
    }

    #[test]
    fn the_account_bound_stays_tighter_than_the_global_bound() {
        assert!(
            ACCOUNT_ATTEMPT_LIMIT < GLOBAL_ATTEMPT_LIMIT,
            "one account must be bounded before the whole endpoint is"
        );
    }
}
