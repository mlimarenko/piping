//! Redis cache contract between the observability poller (writer) and the
//! host-labels read endpoint (reader): key layout and payload shapes.

use redis::aio::ConnectionManager;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use piping_inventory_domain::errors::AppError;

use super::super::domain::alerts::HostAlert;

/// Redis key prefix for cached per-host list labels.
pub fn host_labels_cache_key(host_id: Uuid) -> String {
    format!("obs:host:{host_id}")
}

/// Redis key prefix for cached per-host active alerts.
pub fn host_alerts_cache_key(host_id: Uuid, generation: i64) -> String {
    // Pre-stable-ID writers may still run during rollout; their keys are not
    // safe for the stricter alert correlation contract.
    format!("obs:stable-host-alerts:{generation}:{host_id}")
}

/// Redis key of the observability poller's fair-window tick cursor.
///
/// One counter for the whole poller: every tick advances it once, and every
/// host reads its own selected slice at that phase, so a host with more
/// selected metrics than one tick can sample is fully visited over a cycle of
/// ticks instead of being cut at the first window forever.
pub fn observability_tick_cursor_key() -> &'static str {
    "obs:list-poll:cursor"
}

/// Advance the fair-window tick cursor and return the phase this tick uses.
///
/// A tick is the unit of fairness, so the counter must be shared by every
/// worker instance; Redis `INCR` is the existing atomic generation mechanism.
pub async fn advance_observability_tick_cursor(
    redis: &mut ConnectionManager,
) -> Result<u64, AppError> {
    piping_inventory_domain::cache::redis::cache::increment(redis, observability_tick_cursor_key(), 1).await
}

/// Batch-read the cached label payloads for `host_ids` in one `MGET`.
///
/// The poller merges a tick's fresh window into the previous payload, so it
/// needs the current payload without a per-host round trip. A miss or an
/// undecodable payload is `None`: both mean "no usable previous values", and
/// the tick writes the validated fresh set either way.
pub async fn read_host_labels(
    redis: &mut ConnectionManager,
    host_ids: &[Uuid],
) -> Result<Vec<Option<CachedHostLabels>>, AppError> {
    if host_ids.is_empty() {
        return Ok(Vec::new());
    }
    let keys: Vec<String> = host_ids
        .iter()
        .map(|host_id| host_labels_cache_key(*host_id))
        .collect();
    let values = piping_inventory_domain::cache::redis::cache::mget(redis, &keys).await?;
    if values.len() != keys.len() {
        return Err(AppError::Internal(format!(
            "host labels MGET returned {} values for {} keys",
            values.len(),
            keys.len()
        )));
    }
    Ok(values
        .into_iter()
        .map(|raw| {
            raw.and_then(|raw| serde_json::from_str::<CachedHostLabels>(&raw).ok())
        })
        .collect())
}

/// A database-owned epoch covering every effective alert identity input.
pub async fn alert_cache_generation(pool: &PgPool) -> Result<i64, AppError> {
    sqlx::query_scalar("SELECT generation FROM monitoring_alert_generation WHERE singleton")
        .fetch_one(pool)
        .await
        .map_err(AppError::DatabaseSource)
}

/// A single cached metric value for a host, enriched with the host-specific
/// descriptor display fields so the read endpoint serves a self-contained
/// label. New non-`Option` fields intentionally lack `#[serde(default)]`:
/// pre-rollout cached payloads then fail to deserialize, are surfaced as
/// `stale` by `fetch_host_labels`, and the poller rewrites them within the
/// 3x-interval TTL.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedHostMetric {
    pub metric_query_id: Option<Uuid>,
    pub source_type: Option<String>,
    pub query_type: Option<String>,
    pub query: String,
    pub value: Value,
    pub label: Option<String>,
    pub unit: Option<String>,
    pub value_type: Option<String>,
    pub widget_type: Option<String>,
    pub list_render: String,
    pub options: Value,
    /// Visual grouping copied from the descriptor. `Option`/`#[serde(default)]`
    /// is the rollover-safe pattern: pre-rollout cached payloads omit the key
    /// and deserialize to `None` rather than failing and being flagged stale.
    /// The poller rewrites the field within the TTL.
    #[serde(default)]
    pub category: Option<String>,
    /// Optional backend semantic copied from the descriptor. `Option` keeps
    /// pre-rollout Redis payloads readable while the poller rewrites them.
    #[serde(default)]
    pub semantic: Option<String>,
    /// Source-native observation time of this sample, when the provider
    /// supplies one (Zabbix `clock`). Prometheus-compatible sources have no
    /// native clock, so this stays `None` rather than inventing the fetch time.
    /// `#[serde(default)]` keeps payloads written before the field existed
    /// readable: they deserialize as `None` and the poller rewrites them.
    #[serde(default)]
    pub observed_at: Option<String>,
    /// Source-owned expiry of this sample (`observed_at + source ttl`). Only
    /// meaningful together with [`Self::observed_at`]; both are `None` when the
    /// provider has no native clock and the cache payload age is the only
    /// freshness signal.
    #[serde(default)]
    pub expires_at: Option<String>,
    /// When the poller last fetched this value's own sample.
    ///
    /// Cache age, not a sample clock: a Prometheus series carries no native
    /// time, so this is the only signal that can tell a value refreshed this
    /// tick from one retained from an earlier window. `#[serde(default)]` keeps
    /// pre-rollout payloads readable; a missing value is retained until the
    /// poller rewrites it. A merge preserves the previous value's `cached_at`,
    /// so another window refreshing the payload cannot make this metric
    /// evergreen.
    #[serde(default)]
    pub cached_at: Option<String>,
}

/// The Redis-cached payload for one host.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedHostLabels {
    pub metrics: Vec<CachedHostMetric>,
    pub updated_at: String,
}

/// The Redis-cached active-alerts payload for one host and database generation.
/// `HostAlert` is reused verbatim as the cache element and the response shape.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedHostAlerts {
    pub alerts: Vec<HostAlert>,
    pub updated_at: String,
}

/// One host's cached observability state as read back from Redis.
///
/// `labels` is `None` on a labels-cache miss or an undecodable payload (the
/// read endpoint surfaces those as `stale`). An alerts-cache miss is distinct
/// from an authoritative empty result; an undecodable alerts payload is an error.
#[derive(Debug, Clone)]
pub struct CachedHostState {
    pub labels: Option<CachedHostLabels>,
    pub alerts: Option<CachedHostAlerts>,
}

/// Batch-read the cached labels + alerts payloads for `host_ids` in a single
/// `MGET` round trip — the labels keys are concatenated with the alerts keys
/// (labels first) and the combined response is split on return, instead of
/// one `MGET` per cache family (2 round trips -> 1 for any batch size).
///
/// Returns one entry per requested id, in request order.
///
/// # Errors
///
/// Returns database or Redis errors, an invalid alerts-payload error, or an
/// internal error if the `MGET` response is not positionally aligned.
pub async fn read_host_states(
    db_pool: &PgPool,
    redis: &mut ConnectionManager,
    host_ids: &[Uuid],
    generation: i64,
) -> Result<Vec<CachedHostState>, AppError> {
    if host_ids.is_empty() {
        return Ok(Vec::new());
    }
    let keys: Vec<String> = host_ids
        .iter()
        .map(|host_id| host_labels_cache_key(*host_id))
        .chain(
            host_ids
                .iter()
                .map(|host_id| host_alerts_cache_key(*host_id, generation)),
        )
        .collect();
    let values = piping_inventory_domain::cache::redis::cache::mget(redis, &keys).await?;
    if values.len() != keys.len() {
        return Err(AppError::Internal(format!(
            "host cache MGET returned {} values for {} keys",
            values.len(),
            keys.len()
        )));
    }
    // A concurrent change may commit while Redis is answering. Never decode
    // or return alerts from the old generation in that case.
    let generation_still_current = alert_cache_generation(db_pool).await? == generation;
    let (label_values, alert_values) = values.split_at(host_ids.len());
    label_values
        .iter()
        .zip(alert_values)
        .map(|(label_raw, alert_raw)| {
            Ok(CachedHostState {
                labels: label_raw
                    .as_deref()
                    .and_then(|raw| serde_json::from_str::<CachedHostLabels>(raw).ok()),
                alerts: if generation_still_current {
                    decode_cached_alerts(alert_raw.as_deref())?
                } else {
                    None
                },
            })
        })
        .collect()
}

fn decode_cached_alerts(raw: Option<&str>) -> Result<Option<CachedHostAlerts>, AppError> {
    match raw {
        Some(raw) => serde_json::from_str::<CachedHostAlerts>(raw)
            .map(Some)
            .map_err(|error| {
                AppError::Internal(format!("Invalid host alerts cache payload: {error}"))
            }),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use piping_inventory_domain::inventory::application::mutation_context::{
        InternalMutationOrigin, InventoryMutationContext,
    };
    use piping_inventory_domain::inventory::infrastructure::persistence::repositories::write_transaction;
    use sqlx::{Postgres, Transaction};

    async fn inventory_fixture_transaction(pool: &PgPool) -> Transaction<'static, Postgres> {
        InventoryMutationContext::internal(InternalMutationOrigin::RestoreRun(Uuid::now_v7()))
            .unwrap()
            .scope(write_transaction::begin(pool))
            .await
            .unwrap()
    }

    async fn current_states(
        pool: &PgPool,
        redis: &mut ConnectionManager,
        ids: &[Uuid],
    ) -> Vec<CachedHostState> {
        let generation = alert_cache_generation(pool).await.unwrap();
        read_host_states(pool, redis, ids, generation)
            .await
            .unwrap()
    }

    #[sqlx::test(migrations = "../../apps/api/migrations")]
    #[ignore = "requires disposable PostgreSQL and Redis servers"]
    async fn alert_cache_rebind_refuses_previous_owner(pool: sqlx::PgPool) {
        let first = Uuid::now_v7();
        let second = Uuid::now_v7();
        let alert = Uuid::now_v7();
        let target = Uuid::now_v7();
        for (id, slug) in [(first, "first"), (second, "second")] {
            sqlx::query("INSERT INTO monitoring_query_source(id,name,slug,source_type,query_url) VALUES ($1,$2,$2,'zabbix','https://zabbix.example/api_jsonrpc.php')")
                .bind(id).bind(slug).execute(&pool).await.unwrap();
        }
        let assignment: Uuid = sqlx::query_scalar("INSERT INTO monitoring_query_source_assignment(query_source_id,scope_type,scope_id,options) VALUES ($1,'connection_target',$2,'{\"zabbix_hostid\":\"42\"}') RETURNING id")
            .bind(first).bind(target).fetch_one(&pool).await.unwrap();
        sqlx::query("INSERT INTO monitoring_alert_source(id,name,source_type,query_url,query_source_id) VALUES ($1,'Alert','zabbix',NULL,$2)")
            .bind(alert).bind(first).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO monitoring_alert_source_assignment(alert_source_id,scope_type,scope_id) VALUES ($1,'connection_target',$2)")
            .bind(alert).bind(target).execute(&pool).await.unwrap();
        let mut tx = inventory_fixture_transaction(&pool).await;
        let ip: Uuid = sqlx::query_scalar(
            "INSERT INTO ipam_ipaddress(custom_field_data,address,status,dns_name,description,comments) VALUES ('{}','192.0.2.10','active','','','') RETURNING id"
        ).fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        let redis_url = std::env::var("PIP659_TEST_REDIS_URL").unwrap();
        let mut redis = redis::Client::open(redis_url)
            .unwrap()
            .get_connection_manager()
            .await
            .unwrap();
        let payload = serde_json::json!({"alerts":[{"severity":"high","name":"old owner","summary":null,"since":null}],"updated_at":"2026-01-01T00:00:00Z"}).to_string();
        let old_generation = alert_cache_generation(&pool).await.unwrap();
        piping_inventory_domain::cache::redis::cache::set_many(
            &mut redis,
            &[(
                format!("obs:host-alerts-generation:{old_generation}:{target}"),
                payload.clone(),
            )],
            60,
        )
        .await
        .into_iter()
        .next()
        .unwrap()
        .unwrap();
        assert!(
            current_states(&pool, &mut redis, &[target]).await[0]
                .alerts
                .is_none(),
            "pre-stable-ID cache payload must not be read"
        );
        piping_inventory_domain::cache::redis::cache::set_many(
            &mut redis,
            &[(
                host_alerts_cache_key(target, old_generation),
                payload.clone(),
            )],
            60,
        )
        .await
        .into_iter()
        .next()
        .unwrap()
        .unwrap();
        assert!(
            current_states(&pool, &mut redis, &[target]).await[0]
                .alerts
                .is_some()
        );
        // The provisioning drift scheduler executes this update even when no
        // binding needs work; it must not invalidate every alert on each tick.
        sqlx::query("UPDATE monitoring_host_binding SET revision=revision+1 WHERE false")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(alert_cache_generation(&pool).await.unwrap(), old_generation);
        let mut tx = inventory_fixture_transaction(&pool).await;
        sqlx::query("UPDATE ipam_ipaddress SET description='annotation' WHERE id=$1")
            .bind(ip)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(alert_cache_generation(&pool).await.unwrap(), old_generation);
        assert!(
            current_states(&pool, &mut redis, &[target]).await[0]
                .alerts
                .is_some()
        );
        let mut tx = inventory_fixture_transaction(&pool).await;
        sqlx::query("UPDATE ipam_ipaddress SET address='192.0.2.11' WHERE id=$1")
            .bind(ip)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert!(
            current_states(&pool, &mut redis, &[target]).await[0]
                .alerts
                .is_none()
        );
        let before_mapping_change = alert_cache_generation(&pool).await.unwrap();
        piping_inventory_domain::cache::redis::cache::set_many(
            &mut redis,
            &[(
                host_alerts_cache_key(target, before_mapping_change),
                payload.clone(),
            )],
            60,
        )
        .await
        .into_iter()
        .next()
        .unwrap()
        .unwrap();

        // A mapping-only edit invalidates the cache even when the linked source
        // and alert source do not change.
        sqlx::query("UPDATE monitoring_query_source_assignment SET options='{\"zabbix_hostid\":\"77\"}' WHERE id=$1")
            .bind(assignment).execute(&pool).await.unwrap();
        assert!(
            current_states(&pool, &mut redis, &[target]).await[0]
                .alerts
                .is_none()
        );
        assert!(
            read_host_states(&pool, &mut redis, &[target], old_generation)
                .await
                .unwrap()[0]
                .alerts
                .is_none(),
            "a reader with an earlier snapshot must reject the old key"
        );

        let binding: Uuid = sqlx::query_scalar(
            "INSERT INTO monitoring_host_binding(query_source_id,object_kind,object_id,object_name,zabbix_hostid,state) VALUES ($1,'device',$2,'device','42','active') RETURNING id"
        ).bind(first).bind(target).fetch_one(&pool).await.unwrap();
        let binding_generation = alert_cache_generation(&pool).await.unwrap();
        piping_inventory_domain::cache::redis::cache::set_many(
            &mut redis,
            &[(
                host_alerts_cache_key(target, binding_generation),
                payload.clone(),
            )],
            60,
        )
        .await
        .into_iter()
        .next()
        .unwrap()
        .unwrap();
        sqlx::query("UPDATE monitoring_host_binding SET zabbix_hostid='77' WHERE id=$1")
            .bind(binding)
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            current_states(&pool, &mut redis, &[target]).await[0]
                .alerts
                .is_none()
        );

        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let writer_barrier = barrier.clone();
        let mut late_redis = redis.clone();
        let late_payload = payload.clone();
        let late_writer = tokio::spawn(async move {
            writer_barrier.wait().await;
            piping_inventory_domain::cache::redis::cache::set_many(
                &mut late_redis,
                &[(host_alerts_cache_key(target, old_generation), late_payload)],
                60,
            )
            .await
            .into_iter()
            .next()
            .unwrap()
            .unwrap();
        });
        sqlx::query("UPDATE monitoring_query_source_assignment SET query_source_id=$1,options='{\"zabbix_hostid\":\"77\"}' WHERE id=$2")
            .bind(second).bind(assignment).execute(&pool).await.unwrap();
        sqlx::query("UPDATE monitoring_alert_source SET query_source_id=$1 WHERE id=$2")
            .bind(second)
            .bind(alert)
            .execute(&pool)
            .await
            .unwrap();
        barrier.wait().await;
        late_writer.await.unwrap();
        let states = current_states(&pool, &mut redis, &[target]).await;
        assert!(
            states[0].alerts.is_none(),
            "rebound host must not receive the previous owner's alert"
        );

        let current = alert_cache_generation(&pool).await.unwrap();
        let key = host_alerts_cache_key(target, current);
        piping_inventory_domain::cache::redis::cache::set_many(
            &mut redis,
            &[(key.clone(), payload.clone())],
            60,
        )
        .await
        .into_iter()
        .next()
        .unwrap()
        .unwrap();
        assert!(
            current_states(&pool, &mut redis, &[target]).await[0]
                .alerts
                .is_some()
        );
        let ttl: i64 = redis::cmd("TTL")
            .arg(&key)
            .query_async(&mut redis)
            .await
            .unwrap();
        assert!(ttl > 0 && ttl <= 60);
        sqlx::query("UPDATE monitoring_query_source SET enabled=false WHERE id=$1")
            .bind(second)
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            current_states(&pool, &mut redis, &[target]).await[0]
                .alerts
                .is_none()
        );
        let current = alert_cache_generation(&pool).await.unwrap();
        piping_inventory_domain::cache::redis::cache::set_many(
            &mut redis,
            &[(host_alerts_cache_key(target, current), payload)],
            60,
        )
        .await
        .into_iter()
        .next()
        .unwrap()
        .unwrap();
        sqlx::query("DELETE FROM monitoring_alert_source_assignment WHERE alert_source_id=$1")
            .bind(alert)
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            current_states(&pool, &mut redis, &[target]).await[0]
                .alerts
                .is_none()
        );
    }

    #[test]
    fn alert_cache_miss_differs_from_successful_empty() {
        let missing = decode_cached_alerts(None).expect("cache miss");
        let empty =
            decode_cached_alerts(Some(r#"{"alerts":[],"updated_at":"2026-01-01T00:00:00Z"}"#))
                .expect("cached empty result");
        assert!(missing.is_none());
        let payload = empty.as_ref().expect("successful empty cache is present");
        assert!(payload.alerts.is_empty());
        assert_eq!(payload.updated_at, "2026-01-01T00:00:00Z");
        assert_ne!(
            serde_json::to_value(missing).unwrap(),
            serde_json::to_value(empty).unwrap()
        );
    }

    #[test]
    fn cached_host_metric_identity_and_category_round_trip_through_serde() {
        let metric = CachedHostMetric {
            metric_query_id: Some(Uuid::from_u128(7)),
            source_type: Some("prometheus".to_owned()),
            query_type: Some("promql".to_owned()),
            query: "up".to_string(),
            value: Value::Null,
            label: Some("Up".to_string()),
            unit: None,
            value_type: Some("state".to_string()),
            widget_type: Some("badge".to_string()),
            list_render: "auto".to_string(),
            options: Value::Object(serde_json::Map::new()),
            category: Some("System".to_string()),
            semantic: Some("availability".to_string()),
            observed_at: Some("2026-01-01T00:00:00Z".to_string()),
            expires_at: Some("2026-01-01T00:05:00Z".to_string()),
            cached_at: Some("2026-01-01T00:00:01Z".to_string()),
        };
        let json = serde_json::to_string(&metric).expect("serialize");
        let decoded: CachedHostMetric = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(decoded.category.as_deref(), Some("System"));
        assert_eq!(decoded.query, "up");
        assert_eq!(decoded.metric_query_id, Some(Uuid::from_u128(7)));
        assert_eq!(decoded.source_type.as_deref(), Some("prometheus"));
        assert_eq!(decoded.query_type.as_deref(), Some("promql"));
    }

    #[test]
    fn cached_host_metric_category_defaults_to_none_for_pre_rollout_payload() {
        // A payload written by the previous binary (no `category` key). Must
        // deserialize successfully so the read endpoint does NOT flag the
        // cache row as stale before the poller TTL rewrite.
        let pre_rollout = serde_json::json!({
            "query": "up",
            "value": null,
            "label": "Up",
            "unit": null,
            "value_type": "state",
            "widget_type": "badge",
            "list_render": "auto",
            "options": {}
        });
        let decoded: CachedHostMetric =
            serde_json::from_value(pre_rollout).expect("backward-compat decode");
        assert!(decoded.category.is_none());
    }

    #[test]
    fn missing_alerts_are_empty_but_corrupt_alerts_are_an_error() {
        assert!(
            decode_cached_alerts(None)
                .expect("a missing alerts key means no cached alerts")
                .is_none()
        );
        assert!(
            decode_cached_alerts(Some("not-json")).is_err(),
            "an unreadable alerts value must not become an authoritative empty list"
        );
    }
}
