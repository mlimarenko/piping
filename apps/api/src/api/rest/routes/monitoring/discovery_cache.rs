//! Single-flight cache for the machine service-discovery snapshot.
//!
//! `/api/v1/monitoring/sd` renders the whole fleet from one repeatable-read
//! transaction, and vmagent scrapes it on a fixed interval. A per-request render
//! therefore spends a pooled PostgreSQL connection on identical rows. One entry
//! per distinct query is reused for [`DEFAULT_TTL`]; a concurrent miss renders
//! once and every waiter receives that render's outcome, while a failed render
//! is never stored for later requests.
//!
//! Distinct queries serialize on one refresh lock: at most one render touches
//! the database at a time, so a burst of different service-discovery requests
//! cannot exhaust the pool. A request claims its query — and locks its slot —
//! before queuing for that lock, so same-key requests that arrive while another
//! key renders wait on one shared render. The rendered groups are serialized
//! once; requests answer from the cached [`DiscoverySnapshot::groups`] value.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::sync::{Arc, Mutex as StdMutex, MutexGuard};
use std::time::Duration;

use axum::response::Response;
use serde_json::Value;
use tokio::sync::Mutex;
use tokio::time::Instant;

use piping_inventory_domain::errors::AppError;

use crate::api::middleware::error::log_app_error;
use crate::api::rest::error_mapping::{
    RestErrorMetadata, error_response_from_metadata, rest_error_metadata,
};

use super::discovery::DiscoveryRender;

/// How long one rendered snapshot answers every request with the same query.
pub(crate) const DEFAULT_TTL: Duration = Duration::from_secs(10);

/// Maximum number of cached snapshots.
pub(crate) const DEFAULT_CAPACITY: usize = 64;

/// Outcome of one render attempt.
///
/// `Err` carries the failed render's client-visible answer: every request that
/// waited on that render receives it, but the cache never stores it.
pub(crate) type DiscoverySnapshotOutcome = Result<Arc<DiscoverySnapshot>, Arc<SharedRenderError>>;

/// One rendered snapshot. `groups` is serialized once per render; each request
/// answers with the shared value instead of serializing the fleet again.
#[derive(Debug)]
pub(crate) struct DiscoverySnapshot {
    pub(crate) groups: Value,
    pub(crate) targets_count: usize,
}

impl DiscoverySnapshot {
    pub(crate) fn from_render(render: DiscoveryRender) -> Result<Self, AppError> {
        Ok(Self {
            groups: serde_json::to_value(render.groups)?,
            targets_count: render.targets_count,
        })
    }
}

/// A failed render's answer, kept as data because `AppError` is not `Clone`.
///
/// The stored metadata is the canonical REST mapping; the request trace id is
/// added per response by [`error_response_from_metadata`].
#[derive(Debug)]
pub(crate) struct SharedRenderError {
    metadata: RestErrorMetadata,
    display: String,
}

impl SharedRenderError {
    fn from_app_error(error: AppError) -> Self {
        let display = error.to_string();
        Self {
            metadata: rest_error_metadata(error),
            display,
        }
    }

    /// Answer one request with the failed render.
    pub(crate) fn response(&self) -> Response {
        log_app_error(self.metadata.status, &self.display);
        error_response_from_metadata(&self.metadata)
    }
}

/// Handle for one in-flight render. The leader publishes its outcome under the
/// lock, so a waiter either observes it or, when the leader was cancelled
/// before publishing, takes over as the next leader.
type RenderSlot = Arc<Mutex<Option<DiscoverySnapshotOutcome>>>;

struct CacheEntry {
    value: Arc<DiscoverySnapshot>,
    stored_at: Instant,
    sequence: u64,
}

#[derive(Default)]
struct CacheState {
    entries: HashMap<String, CacheEntry>,
    inflight: HashMap<String, RenderSlot>,
    sequence: u64,
}

impl CacheState {
    /// Answer from a cached entry, or claim the key for this request.
    ///
    /// Purging and the cache/in-flight check happen under one state lock, so a
    /// request either reads the entry, joins the registered render, or becomes
    /// the single owner of the key.
    fn claim(&mut self, key: &str, slot: &RenderSlot, ttl: Duration) -> Claim {
        let now = Instant::now();
        self.entries
            .retain(|_, entry| now.saturating_duration_since(entry.stored_at) < ttl);
        if let Some(entry) = self.entries.get(key) {
            return Claim::Cached(entry.value.clone());
        }
        if let Some(existing) = self.inflight.get(key) {
            return Claim::Join(existing.clone());
        }
        self.inflight.insert(key.to_string(), slot.clone());
        Claim::Owned
    }

    fn store(&mut self, key: String, value: Arc<DiscoverySnapshot>, capacity: usize) {
        self.sequence = self.sequence.wrapping_add(1);
        self.entries.insert(
            key,
            CacheEntry {
                value,
                stored_at: Instant::now(),
                sequence: self.sequence,
            },
        );
        while self.entries.len() > capacity {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.sequence)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }

    fn remove_registration(&mut self, key: &str, slot: &RenderSlot) {
        if self
            .inflight
            .get(key)
            .is_some_and(|current| Arc::ptr_eq(current, slot))
        {
            self.inflight.remove(key);
        }
    }
}

/// How one request relates to a key at claim time.
enum Claim {
    /// A fresh snapshot is already cached.
    Cached(Arc<DiscoverySnapshot>),
    /// Another request owns the key; wait for its outcome.
    Join(RenderSlot),
    /// This request now owns the key and must render it.
    Owned,
}

/// Removes the in-flight registration when the leader leaves, however it
/// leaves: a normal publish removes it through [`DiscoverySnapshotCache::publish`],
/// and a cancelled or panicked leader drops this guard. Without the drop path a
/// cancelled render would keep its key registered forever.
struct Registration<'a> {
    cache: &'a DiscoverySnapshotCache,
    key: String,
    slot: RenderSlot,
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.cache
            .lock_state()
            .remove_registration(&self.key, &self.slot);
    }
}

pub(crate) struct DiscoverySnapshotCache {
    ttl: Duration,
    capacity: usize,
    state: StdMutex<CacheState>,
    /// One render at a time, for any key. Serializing distinct misses keeps the
    /// database pool safe from a burst of concurrent service-discovery queries.
    refresh: Mutex<()>,
}

impl DiscoverySnapshotCache {
    pub(crate) fn new(ttl: Duration, capacity: usize) -> Self {
        Self {
            ttl,
            capacity: capacity.max(1),
            state: StdMutex::new(CacheState::default()),
            refresh: Mutex::new(()),
        }
    }

    pub(crate) fn with_defaults() -> Self {
        Self::new(DEFAULT_TTL, DEFAULT_CAPACITY)
    }

    /// Answer from the cache, or render once for every request that waits on
    /// the same key.
    pub(crate) async fn get_or_render<F, Fut>(
        &self,
        key: &str,
        render: F,
    ) -> DiscoverySnapshotOutcome
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<DiscoverySnapshot, AppError>>,
    {
        if let Some(value) = self.cached(key) {
            return Ok(value);
        }
        self.lead(key, render).await
    }

    /// Render one key, or wait for the request that already owns it.
    ///
    /// The key is claimed — and its slot locked — before this request queues for
    /// the refresh lock, so a same-key request that arrives while another key is
    /// rendering waits on this slot and receives this render's outcome instead
    /// of starting a second render. Distinct keys still serialize on the refresh
    /// lock, keeping at most one render on the database.
    async fn lead<F, Fut>(&self, key: &str, render: F) -> DiscoverySnapshotOutcome
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<DiscoverySnapshot, AppError>>,
    {
        loop {
            let slot: RenderSlot = Arc::new(Mutex::new(None));
            // Lock the fresh slot before it becomes visible: a waiter that finds
            // it must block until this request publishes, never observe an
            // unclaimed slot.
            let mut slot_guard = slot.lock().await;
            let claim = self.lock_state().claim(key, &slot, self.ttl);
            match claim {
                Claim::Cached(value) => return Ok(value),
                Claim::Join(existing) => {
                    drop(slot_guard);
                    if let Some(outcome) = Self::join(&existing).await {
                        return outcome;
                    }
                    // The owner vanished before publishing. Let its registration
                    // drop, then try to claim the key again.
                    tokio::task::yield_now().await;
                }
                Claim::Owned => {
                    let registration = Registration {
                        cache: self,
                        key: key.to_string(),
                        slot: slot.clone(),
                    };
                    let refresh_guard = self.refresh.lock().await;
                    let outcome = Self::outcome(render().await);
                    *slot_guard = Some(outcome.clone());
                    self.publish(key, &slot, &outcome);
                    drop(slot_guard);
                    drop(registration);
                    drop(refresh_guard);
                    return outcome;
                }
            }
        }
    }

    fn publish(&self, key: &str, slot: &RenderSlot, outcome: &DiscoverySnapshotOutcome) {
        let mut state = self.lock_state();
        state.remove_registration(key, slot);
        if let Ok(value) = outcome {
            state.store(key.to_string(), value.clone(), self.capacity);
        }
    }

    fn cached(&self, key: &str) -> Option<Arc<DiscoverySnapshot>> {
        let mut state = self.lock_state();
        let now = Instant::now();
        state
            .entries
            .retain(|_, entry| now.saturating_duration_since(entry.stored_at) < self.ttl);
        state.entries.get(key).map(|entry| entry.value.clone())
    }

    /// Wait for the registered render's outcome. `None` means the leader was
    /// cancelled or panicked before publishing.
    async fn join(slot: &RenderSlot) -> Option<DiscoverySnapshotOutcome> {
        slot.lock().await.clone()
    }

    fn outcome(result: Result<DiscoverySnapshot, AppError>) -> DiscoverySnapshotOutcome {
        result
            .map(Arc::new)
            .map_err(|error| Arc::new(SharedRenderError::from_app_error(error)))
    }

    fn lock_state(&self) -> MutexGuard<'_, CacheState> {
        match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

/// Cache key for one service-discovery query.
///
/// Decoded parameter pairs are grouped by name in sorted order and `token` is
/// dropped, so parameter order and the caller's secret do not create entries.
/// Repeated values keep their request order because `label` is order-sensitive:
/// `parse_extra_labels` lets a later occurrence of a label key overwrite an
/// earlier one, so `label=x:1&label=x:2` and its reverse render different data.
pub(crate) fn discovery_cache_key(raw_query: Option<&str>) -> String {
    let mut grouped = BTreeMap::<String, Vec<String>>::new();
    if let Some(raw_query) = raw_query {
        for (name, value) in url::form_urlencoded::parse(raw_query.as_bytes()) {
            if name == "token" {
                continue;
            }
            grouped
                .entry(name.into_owned())
                .or_default()
                .push(value.into_owned());
        }
    }
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (name, values) in grouped {
        for value in values {
            serializer.append_pair(&name, &value);
        }
    }
    serializer.finish()
}

#[cfg(test)]
impl DiscoverySnapshotCache {
    fn inflight_len(&self) -> usize {
        self.lock_state().inflight.len()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::sync::Semaphore;

    use super::*;

    fn snapshot(targets_count: usize) -> DiscoverySnapshot {
        DiscoverySnapshot {
            groups: serde_json::json!([]),
            targets_count,
        }
    }

    fn counted<'a>(
        renders: &'a AtomicUsize,
        targets_count: usize,
    ) -> impl FnOnce() -> std::future::Ready<Result<DiscoverySnapshot, AppError>> + 'a {
        move || {
            renders.fetch_add(1, Ordering::SeqCst);
            std::future::ready(Ok(snapshot(targets_count)))
        }
    }

    /// Park the test until the leader has entered its renderer.
    async fn wait_for_render(renders: &AtomicUsize) {
        for _ in 0..10_000 {
            if renders.load(Ordering::SeqCst) > 0 {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("renderer never started");
    }

    /// Park the test until exactly `expected` keys are registered.
    async fn wait_for_inflight(cache: &DiscoverySnapshotCache, expected: usize) {
        for _ in 0..10_000 {
            if cache.inflight_len() == expected {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("in-flight registrations never reached {expected}");
    }

    #[test]
    fn cache_key_normalizes_parameter_order_and_drops_the_token() {
        assert_eq!(
            discovery_cache_key(Some("b=2&a=1")),
            discovery_cache_key(Some("a=1&b=2"))
        );
        assert_eq!(
            discovery_cache_key(Some("token=first&kind=all")),
            discovery_cache_key(Some("kind=all&token=second"))
        );
        assert_eq!(discovery_cache_key(None), discovery_cache_key(Some("")));
        assert_eq!(
            discovery_cache_key(Some("a=1&b=1&a=2")),
            discovery_cache_key(Some("b=1&a=1&a=2"))
        );
    }

    #[test]
    fn cache_key_keeps_repeated_label_order() {
        assert_ne!(
            discovery_cache_key(Some("label=x:1&label=x:2")),
            discovery_cache_key(Some("label=x:2&label=x:1"))
        );
    }

    #[tokio::test]
    async fn reversed_repeated_label_queries_render_separately() {
        let cache = DiscoverySnapshotCache::with_defaults();
        let renders = AtomicUsize::new(0);
        for raw_query in ["label=x:1&label=x:2", "label=x:2&label=x:1"] {
            let key = discovery_cache_key(Some(raw_query));
            cache
                .get_or_render(&key, counted(&renders, 1))
                .await
                .expect("render");
        }
        assert_eq!(renders.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn repeated_requests_share_one_render_until_the_ttl_expires() {
        let cache = DiscoverySnapshotCache::new(Duration::from_secs(10), 64);
        let renders = AtomicUsize::new(0);
        let key = discovery_cache_key(Some("kind=all"));

        for _ in 0..3 {
            cache
                .get_or_render(&key, counted(&renders, 3))
                .await
                .expect("render");
        }
        assert_eq!(renders.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn ttl_hit_then_expiry_after_the_configured_lifetime() {
        let cache = DiscoverySnapshotCache::new(Duration::from_secs(10), 64);
        let renders = AtomicUsize::new(0);
        let key = discovery_cache_key(Some("kind=all"));

        cache
            .get_or_render(&key, counted(&renders, 7))
            .await
            .expect("render");
        tokio::time::advance(Duration::from_secs(9)).await;
        let hit = cache
            .get_or_render(&key, counted(&renders, 7))
            .await
            .expect("hit");
        assert_eq!(hit.targets_count, 7);
        assert_eq!(renders.load(Ordering::SeqCst), 1);

        tokio::time::advance(Duration::from_secs(1)).await;
        cache
            .get_or_render(&key, counted(&renders, 7))
            .await
            .expect("render");
        assert_eq!(renders.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn capacity_evicts_the_oldest_entry() {
        let cache = DiscoverySnapshotCache::new(Duration::from_secs(10), 2);
        let renders = AtomicUsize::new(0);
        for key in ["a", "b", "c"] {
            cache
                .get_or_render(key, counted(&renders, 1))
                .await
                .expect("render");
        }
        cache
            .get_or_render("a", counted(&renders, 1))
            .await
            .expect("render");
        assert_eq!(renders.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn concurrent_misses_render_once_for_every_waiter() {
        let cache = Arc::new(DiscoverySnapshotCache::with_defaults());
        let renders = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(Semaphore::new(0));
        let mut tasks = Vec::new();
        for _ in 0..4 {
            let cache = cache.clone();
            let renders = renders.clone();
            let gate = gate.clone();
            tasks.push(tokio::spawn(async move {
                cache
                    .get_or_render("kind=all", || async move {
                        renders.fetch_add(1, Ordering::SeqCst);
                        gate.acquire().await.expect("gate").forget();
                        Ok(snapshot(2))
                    })
                    .await
            }));
        }

        wait_for_render(&renders).await;
        assert_eq!(cache.inflight_len(), 1);
        gate.add_permits(1);
        let outcomes = tokio::time::timeout(Duration::from_secs(5), async {
            let mut outcomes = Vec::new();
            for task in tasks {
                outcomes.push(task.await.expect("task"));
            }
            outcomes
        })
        .await
        .expect("waiters returned");

        assert_eq!(renders.load(Ordering::SeqCst), 1);
        let first = outcomes[0].as_ref().expect("render").clone();
        for outcome in &outcomes {
            let value = outcome.as_ref().expect("render").clone();
            assert!(Arc::ptr_eq(&first, &value));
        }
        assert_eq!(cache.inflight_len(), 0);
    }

    #[tokio::test]
    async fn failed_render_reaches_waiters_but_is_not_cached() {
        let cache = Arc::new(DiscoverySnapshotCache::with_defaults());
        let renders = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(Semaphore::new(0));
        let mut tasks = Vec::new();
        for _ in 0..3 {
            let cache = cache.clone();
            let renders = renders.clone();
            let gate = gate.clone();
            tasks.push(tokio::spawn(async move {
                cache
                    .get_or_render("kind=all", || async move {
                        renders.fetch_add(1, Ordering::SeqCst);
                        gate.acquire().await.expect("gate").forget();
                        Err(AppError::Validation("render failed".to_string()))
                    })
                    .await
            }));
        }

        wait_for_render(&renders).await;
        gate.add_permits(1);
        let outcomes = tokio::time::timeout(Duration::from_secs(5), async {
            let mut outcomes = Vec::new();
            for task in tasks {
                outcomes.push(task.await.expect("task"));
            }
            outcomes
        })
        .await
        .expect("waiters returned");

        assert_eq!(renders.load(Ordering::SeqCst), 1);
        let first = outcomes[0].as_ref().expect_err("failed render").clone();
        for outcome in &outcomes {
            let error = outcome.as_ref().expect_err("failed render").clone();
            assert!(Arc::ptr_eq(&first, &error));
        }
        assert_eq!(
            first.response().status(),
            axum::http::StatusCode::BAD_REQUEST
        );
        assert_eq!(cache.inflight_len(), 0);

        // The failure is not an entry: the next request renders again.
        cache
            .get_or_render("kind=all", counted(&renders, 4))
            .await
            .expect("fresh render");
        assert_eq!(renders.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn capacity_keeps_same_key_single_flight() {
        let cache = Arc::new(DiscoverySnapshotCache::new(Duration::from_secs(10), 1));
        let renders = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(Semaphore::new(0));
        let mut tasks = Vec::new();
        for _ in 0..3 {
            let cache = cache.clone();
            let renders = renders.clone();
            let gate = gate.clone();
            tasks.push(tokio::spawn(async move {
                cache
                    .get_or_render("kind=all", || async move {
                        renders.fetch_add(1, Ordering::SeqCst);
                        gate.acquire().await.expect("gate").forget();
                        Ok(snapshot(3))
                    })
                    .await
            }));
        }

        wait_for_render(&renders).await;
        assert_eq!(cache.inflight_len(), 1);
        gate.add_permits(1);
        let outcomes = tokio::time::timeout(Duration::from_secs(5), async {
            let mut outcomes = Vec::new();
            for task in tasks {
                outcomes.push(task.await.expect("task"));
            }
            outcomes
        })
        .await
        .expect("waiters returned");

        assert_eq!(renders.load(Ordering::SeqCst), 1);
        let first = outcomes[0].as_ref().expect("render").clone();
        for outcome in &outcomes {
            let value = outcome.as_ref().expect("render").clone();
            assert!(Arc::ptr_eq(&first, &value));
        }
        assert_eq!(cache.inflight_len(), 0);
    }

    #[tokio::test]
    async fn distinct_misses_serialize_behind_one_render() {
        let cache = Arc::new(DiscoverySnapshotCache::new(Duration::from_secs(10), 1));
        let renders = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(Semaphore::new(0));
        let cache_for_leader = cache.clone();
        let renders_for_leader = renders.clone();
        let gate_for_leader = gate.clone();
        let leader = tokio::spawn(async move {
            cache_for_leader
                .get_or_render("a", || async move {
                    renders_for_leader.fetch_add(1, Ordering::SeqCst);
                    gate_for_leader.acquire().await.expect("gate").forget();
                    Ok(snapshot(1))
                })
                .await
        });
        wait_for_render(&renders).await;

        let cache_for_second = cache.clone();
        let renders_for_second = renders.clone();
        let mut second = tokio::spawn(async move {
            cache_for_second
                .get_or_render("b", || async move {
                    renders_for_second.fetch_add(1, Ordering::SeqCst);
                    Ok(snapshot(2))
                })
                .await
        });
        // A second key cannot render while the first holds the refresh lock,
        // yet it is registered so records of its own key wait on it.
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut second)
                .await
                .is_err()
        );
        assert_eq!(cache.inflight_len(), 2);

        gate.add_permits(1);
        tokio::time::timeout(Duration::from_secs(5), leader)
            .await
            .expect("leader returned")
            .expect("task")
            .expect("render");
        second.await.expect("task").expect("render");
        assert_eq!(renders.load(Ordering::SeqCst), 2);
        assert_eq!(cache.inflight_len(), 0);
    }

    #[tokio::test]
    async fn same_key_waiters_queued_behind_another_key_share_one_failure() {
        let cache = Arc::new(DiscoverySnapshotCache::with_defaults());
        let renders = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(Semaphore::new(0));

        // Key `a` owns the refresh lock until the test releases it.
        let cache_for_a = cache.clone();
        let renders_for_a = renders.clone();
        let gate_for_a = gate.clone();
        let first = tokio::spawn(async move {
            cache_for_a
                .get_or_render("a", || async move {
                    renders_for_a.fetch_add(1, Ordering::SeqCst);
                    gate_for_a.acquire().await.expect("gate").forget();
                    Ok(snapshot(1))
                })
                .await
        });
        wait_for_render(&renders).await;

        // The first `b` request claims `b` and then queues for the refresh lock.
        let cache_for_first_b = cache.clone();
        let renders_for_first_b = renders.clone();
        let first_b = tokio::spawn(async move {
            cache_for_first_b
                .get_or_render("b", || async move {
                    renders_for_first_b.fetch_add(1, Ordering::SeqCst);
                    Err(AppError::Validation("b failed".to_string()))
                })
                .await
        });
        wait_for_inflight(&cache, 2).await;

        // The second `b` request joins the registered slot instead of queueing
        // as another renderer.
        let cache_for_second_b = cache.clone();
        let renders_for_second_b = renders.clone();
        let mut second_b = tokio::spawn(async move {
            cache_for_second_b
                .get_or_render("b", || async move {
                    renders_for_second_b.fetch_add(1, Ordering::SeqCst);
                    Err(AppError::Validation("b failed".to_string()))
                })
                .await
        });
        tokio::task::yield_now().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut second_b)
                .await
                .is_err()
        );

        gate.add_permits(1);
        tokio::time::timeout(Duration::from_secs(5), first)
            .await
            .expect("first returned")
            .expect("task")
            .expect("render");

        let outcomes = tokio::time::timeout(Duration::from_secs(5), async {
            let mut outcomes = Vec::new();
            for task in [first_b, second_b] {
                outcomes.push(task.await.expect("task"));
            }
            outcomes
        })
        .await
        .expect("b requests returned");

        assert_eq!(renders.load(Ordering::SeqCst), 2);
        let error = outcomes[0].as_ref().expect_err("failed render").clone();
        let shared = outcomes[1].as_ref().expect_err("failed render").clone();
        assert!(Arc::ptr_eq(&error, &shared));
        assert_eq!(cache.inflight_len(), 0);
    }

    #[tokio::test]
    async fn cancelled_leader_releases_registration_and_the_next_request_renders() {
        let cache = Arc::new(DiscoverySnapshotCache::with_defaults());
        let renders = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(Semaphore::new(0));
        let cache_for_leader = cache.clone();
        let renders_for_leader = renders.clone();
        let gate_for_leader = gate.clone();
        let leader = tokio::spawn(async move {
            cache_for_leader
                .get_or_render("kind=all", || async move {
                    renders_for_leader.fetch_add(1, Ordering::SeqCst);
                    gate_for_leader.acquire().await.expect("gate").forget();
                    Ok(snapshot(1))
                })
                .await
        });
        wait_for_render(&renders).await;
        assert_eq!(cache.inflight_len(), 1);

        leader.abort();
        let error = leader.await.expect_err("leader cancelled");
        assert!(error.is_cancelled());
        assert_eq!(cache.inflight_len(), 0);

        let outcome = cache
            .get_or_render("kind=all", counted(&renders, 5))
            .await
            .expect("render after cancellation");
        assert_eq!(outcome.targets_count, 5);
        assert_eq!(renders.load(Ordering::SeqCst), 2);
        assert_eq!(cache.inflight_len(), 0);
    }

    #[tokio::test]
    async fn waiter_takes_over_after_leader_cancellation() {
        let cache = Arc::new(DiscoverySnapshotCache::with_defaults());
        let renders = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(Semaphore::new(0));
        let cache_for_leader = cache.clone();
        let renders_for_leader = renders.clone();
        let gate_for_leader = gate.clone();
        let leader = tokio::spawn(async move {
            cache_for_leader
                .get_or_render("kind=all", || async move {
                    renders_for_leader.fetch_add(1, Ordering::SeqCst);
                    gate_for_leader.acquire().await.expect("gate").forget();
                    Ok(snapshot(1))
                })
                .await
        });
        wait_for_render(&renders).await;

        let cache_for_waiter = cache.clone();
        let renders_for_waiter = renders.clone();
        let waiter = tokio::spawn(async move {
            cache_for_waiter
                .get_or_render("kind=all", counted(&renders_for_waiter, 9))
                .await
        });
        tokio::task::yield_now().await;
        leader.abort();
        assert!(leader.await.expect_err("leader cancelled").is_cancelled());

        let outcome = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("waiter returned")
            .expect("task")
            .expect("render");
        assert_eq!(outcome.targets_count, 9);
        assert_eq!(renders.load(Ordering::SeqCst), 2);
        assert_eq!(cache.inflight_len(), 0);
    }
}
