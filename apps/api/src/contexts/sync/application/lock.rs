use futures_util::future::BoxFuture;
use redis::aio::ConnectionManager;
use std::{
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use uuid::Uuid;

use piping_inventory_domain::errors::AppError;

/// Redis-based lock for sync jobs.
///
/// Two properties this deliberately gets right, because the previous version
/// got both wrong:
///
/// * **Acquisition is one command.** It used to be `SET NX` followed by a
///   separate `EXPIRE`. Anything between them — a dropped connection, a
///   cancelled future, an error on the second call — left the key with NO
///   expiry, and the provider was then locked out permanently with no path
///   back except deleting the key by hand. `SET key token NX EX ttl` cannot
///   land half-applied.
/// * **Release is owner-checked.** It used to be an unconditional `DEL`, so
///   whoever called it deleted whatever lock was there — including one a
///   different run had legitimately taken after this one's TTL expired. The
///   release is now a compare-and-delete against the token minted at
///   acquisition, so a late releaser is a no-op instead of a lock thief.
#[derive(Clone)]
pub struct SyncLock {
    pub key: String,
    pub ttl_seconds: usize,
}

/// Proof that this caller holds the lock, carrying the token release must
/// match. Deliberately not `Clone`: two holders would defeat the owner check.
#[derive(Debug)]
pub struct SyncLockGuard {
    token: String,
}

/// Renewable domain lease shared by pull, inbound and outbound work.
///
/// The lease names the durable inventory domain, not a transport. Callers
/// resolve that identity (`provider.domain_id` or
/// `MappingConfigDocument.source_domain_id`) before acquiring; there is no
/// fallback to a provider UUID, because two transports of one domain must
/// contend for the same writer lock.
pub struct DomainLease {
    lock: SyncLock,
    guard: Arc<SyncLockGuard>,
    redis: ConnectionManager,
    release_on_drop: AtomicBool,
}

/// A liveness fence does not grant access to inventory objects.
pub trait LivenessFence: Send + Sync {
    fn ensure_live(&self) -> BoxFuture<'_, Result<(), AppError>>;
}

/// Admission failures are distinct from errors reported by a running lease.
#[derive(Debug, thiserror::Error)]
pub enum DomainLeaseError {
    #[error("Sync already running for domain {0}")]
    Busy(Uuid),
    #[error(transparent)]
    Unavailable(#[from] AppError),
}

impl From<DomainLeaseError> for AppError {
    fn from(error: DomainLeaseError) -> Self {
        match error {
            DomainLeaseError::Busy(domain) => {
                Self::Conflict(format!("Sync already running for domain {domain}"))
            }
            DomainLeaseError::Unavailable(error) => error,
        }
    }
}

impl DomainLease {
    pub async fn acquire(
        redis: ConnectionManager,
        domain_id: Uuid,
        ttl: usize,
    ) -> Result<Self, DomainLeaseError> {
        let lock = SyncLock::new(format!("sync:domain:{domain_id}"), ttl.max(1));
        let guard = lock
            .acquire(&mut redis.clone())
            .await?
            .ok_or(DomainLeaseError::Busy(domain_id))?;
        Ok(Self {
            lock,
            guard: Arc::new(guard),
            redis,
            release_on_drop: AtomicBool::new(true),
        })
    }

    pub async fn run<T, F, Work>(self, work: F) -> Result<T, AppError>
    where
        F: FnOnce(Arc<Self>) -> Work,
        Work: Future<Output = Result<T, AppError>>,
    {
        let lease = Arc::new(self);
        let result = {
            let work = work(lease.clone());
            tokio::pin!(work);
            let period = Duration::from_millis(
                ((lease.lock.ttl_seconds as u64).saturating_mul(1000) / 3).max(1),
            );
            let mut renewals = tokio::time::interval(period);
            renewals.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    result = &mut work => break result,
                    _ = renewals.tick() => {
                        if let Err(error) = lease.ensure_live().await { break Err(error); }
                    }
                }
            }
        };
        // A release failure cannot undo committed work; the owner-checked TTL bounds it.
        if let Err(error) = lease
            .lock
            .release(&mut lease.redis.clone(), &lease.guard)
            .await
        {
            tracing::warn!(%error, "Failed to release domain lease");
        }
        lease.release_on_drop.store(false, Ordering::Release);
        result
    }
}

impl Drop for DomainLease {
    fn drop(&mut self) {
        if !self.release_on_drop.load(Ordering::Acquire) {
            return;
        }
        // Cancellation skips run's awaited release. The same token-checked
        // operation is safe even if expiry already admitted a successor.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let lock = self.lock.clone();
        let guard = self.guard.clone();
        let mut redis = self.redis.clone();
        runtime.spawn(async move {
            if let Err(error) = lock.release(&mut redis, &guard).await {
                tracing::warn!(%error, "Failed to release cancelled domain lease");
            }
        });
    }
}

impl LivenessFence for DomainLease {
    fn ensure_live(&self) -> BoxFuture<'_, Result<(), AppError>> {
        Box::pin(async move {
            match self.lock.renew(&mut self.redis.clone(), &self.guard).await {
                Ok(true) => Ok(()),
                Ok(false) => Err(AppError::Conflict("Sync lease ownership was lost".into())),
                Err(_) => Err(AppError::Redis(
                    "Sync lease ownership cannot be verified".into(),
                )),
            }
        })
    }
}

/// Delete the key only when it still holds our token.
///
/// `GET`-then-`DEL` from the client would re-open the same race the owner
/// check exists to close: the TTL can expire and another run can take the lock
/// between the two round trips. A script is one atomic step on the server.
const RELEASE_IF_OWNER: &str = r"
    if redis.call('get', KEYS[1]) == ARGV[1] then
        return redis.call('del', KEYS[1])
    else
        return 0
    end
";

const RENEW_IF_OWNER: &str = r"
    if redis.call('get', KEYS[1]) == ARGV[1] then
        return redis.call('expire', KEYS[1], ARGV[2])
    else
        return 0
    end
";

impl SyncLock {
    pub fn new(key: String, ttl_seconds: usize) -> Self {
        Self { key, ttl_seconds }
    }

    /// Take the lock, or `None` when someone else holds it.
    ///
    /// # Errors
    ///
    /// Returns [`AppError`] when Redis is unreachable.
    pub async fn acquire(
        &self,
        conn: &mut ConnectionManager,
    ) -> Result<Option<SyncLockGuard>, AppError> {
        let token = Uuid::now_v7().to_string();
        // `SET key value NX EX ttl` — atomic; returns nil when the key exists.
        let outcome: Option<String> = redis::cmd("SET")
            .arg(&self.key)
            .arg(&token)
            .arg("NX")
            .arg("EX")
            .arg(self.ttl_seconds)
            .query_async(conn)
            .await?;
        Ok(outcome.map(|_| SyncLockGuard { token }))
    }

    /// Extend the lease atomically, without renewing a successor's lock.
    pub async fn renew(
        &self,
        conn: &mut ConnectionManager,
        guard: &SyncLockGuard,
    ) -> Result<bool, AppError> {
        let renewed: i64 = redis::Script::new(RENEW_IF_OWNER)
            .key(&self.key)
            .arg(&guard.token)
            .arg(self.ttl_seconds)
            .invoke_async(conn)
            .await?;
        Ok(renewed == 1)
    }

    /// Release the lock if we still own it.
    ///
    /// Returns `true` when this call actually removed the lock, and `false`
    /// when it had already expired and possibly been retaken — the caller
    /// overran its TTL, which is worth logging but is not an error.
    ///
    /// # Errors
    ///
    /// Returns [`AppError`] when Redis is unreachable.
    pub async fn release(
        &self,
        conn: &mut ConnectionManager,
        guard: &SyncLockGuard,
    ) -> Result<bool, AppError> {
        let removed: i64 = redis::Script::new(RELEASE_IF_OWNER)
            .key(&self.key)
            .arg(&guard.token)
            .invoke_async(conn)
            .await?;
        Ok(removed == 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires disposable Redis"]
    async fn cancelled_domain_work_releases_only_its_own_lease()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let url = std::env::var("PIPING_REDIS__URL")?;
        let redis = redis::Client::open(url)?.get_connection_manager().await?;
        let domain = Uuid::now_v7();
        let key = format!("sync:domain:{domain}");
        let lease = DomainLease::acquire(redis.clone(), domain, 3600).await?;
        let cleanup_guard = lease.guard.clone();
        let (started, ready) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(lease.run(move |_| async move {
            let _ = started.send(());
            std::future::pending::<Result<(), AppError>>().await
        }));
        ready.await?;
        task.abort();
        assert!(task.await.expect_err("work was aborted").is_cancelled());
        let released = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let exists: bool = redis::cmd("EXISTS")
                    .arg(&key)
                    .query_async(&mut redis.clone())
                    .await?;
                if !exists {
                    return Ok::<(), AppError>(());
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        SyncLock::new(key, 3600)
            .release(&mut redis.clone(), &cleanup_guard)
            .await?;
        released??;
        let successor = DomainLease::acquire(redis.clone(), domain, 3600).await?;
        successor.run(|_| async { Ok(()) }).await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires disposable Redis"]
    async fn cancelled_domain_drop_preserves_a_successor_lease()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let redis = redis::Client::open(std::env::var("PIPING_REDIS__URL")?)?
            .get_connection_manager()
            .await?;
        let domain = Uuid::now_v7();
        let key = format!("sync:domain:{domain}");
        let lease = DomainLease::acquire(redis.clone(), domain, 3600).await?;
        let old_guard = lease.guard.clone();
        let (started, ready) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(lease.run(move |_| async move {
            let _ = started.send(());
            std::future::pending::<Result<(), AppError>>().await
        }));
        ready.await?;
        // Simulate expiry through the native owner-checked release, not DEL.
        assert!(
            SyncLock::new(key.clone(), 3600)
                .release(&mut redis.clone(), &old_guard)
                .await?
        );
        let successor = DomainLease::acquire(redis.clone(), domain, 3600).await?;
        task.abort();
        assert!(task.await.expect_err("old work aborted").is_cancelled());
        tokio::time::timeout(Duration::from_secs(5), async {
            while Arc::strong_count(&old_guard) > 1 {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        successor.ensure_live().await?;
        let exists: bool = redis::cmd("EXISTS")
            .arg(&key)
            .query_async(&mut redis.clone())
            .await?;
        assert!(exists, "cancelled owner cannot remove its successor");
        successor.run(|_| async { Ok(()) }).await?;
        let exists: bool = redis::cmd("EXISTS")
            .arg(&key)
            .query_async(&mut redis.clone())
            .await?;
        assert!(!exists, "normal completion releases synchronously");
        Ok(())
    }
}
