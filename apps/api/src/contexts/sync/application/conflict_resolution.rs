//! Conflict commands are pinned to a preview and serialized by the persisted
//! domain. The lease fences writers; current policy authorizes the effect.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::Utc;
use redis::aio::ConnectionManager;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Row, Transaction};
use uuid::Uuid;

use super::lock::DomainLease;
use super::{CommitPrincipal, PrincipalAuthority, PrincipalCommitAuthorisation};
use crate::contexts::sync::domain::inventory_export::digest;
use crate::contexts::sync::domain::{
    InventoryBinding, InventoryCommitAuthorisation, InventoryEntity, InventoryIdentity, MappingRef,
    OutboundEvent, OutboundEventStatus,
};
use crate::contexts::sync::infrastructure::persistence::live_state;
use crate::contexts::sync::infrastructure::persistence::local_inventory_target::{
    begin_domain_transaction, bound_object_attributes, remove_binding,
};
use crate::contexts::sync::infrastructure::persistence::{
    MappingConfigurationRepository, OutboundEventRepository, SqlxOutboundEventRepository,
};
use piping_inventory_domain::access_control::domain::Action;
use piping_inventory_domain::audit::domain::AuditEvent;
use piping_inventory_domain::audit::infrastructure::persistence::insert_audit_event;
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::shared::request_context::{RequestAuth, RequestContext};

/// The effective ceilings of the deciding principal. `link` is derived: changing
/// or removing a binding requires both write and delete authority, so a caller
/// cannot re-link data it may not delete.
#[derive(Debug, Clone, Copy, Serialize, utoipa::ToSchema)]
pub struct Ceilings {
    pub read: bool,
    pub write: bool,
    pub delete: bool,
    pub link: bool,
}

impl Ceilings {
    #[must_use]
    pub fn new(read: bool, write: bool, delete: bool) -> Self {
        Self {
            read,
            write,
            delete,
            link: write && delete,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Rebaseline,
    KeepLocal,
    KeepRemote,
    Unlink,
    ConfirmDelete,
}

impl Decision {
    /// The inventory actions this decision requires, in evaluation order.
    ///
    /// `unlink` detaches a binding, so it needs both delete and write; the
    /// request admission and the writer's live boundary evaluate this one list.
    #[must_use]
    pub fn actions(self) -> (Action, Option<Action>) {
        match self {
            Self::ConfirmDelete => (Action::Delete, None),
            Self::Unlink => (Action::Delete, Some(Action::Update)),
            Self::Rebaseline | Self::KeepLocal | Self::KeepRemote => (Action::Update, None),
        }
    }
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ConflictSummary {
    pub id: Uuid,
    /// Durable source domain. This is not necessarily the transport row id.
    pub domain_id: Uuid,
    pub provider_name: String,
    pub source_entity: String,
    pub local_id: Uuid,
    pub reason: String,
    pub observation_revision: i64,
    pub mapping_fingerprint: String,
    pub resolved: bool,
    pub decision_command_id: Option<Uuid>,
    pub created_at: chrono::DateTime<Utc>,
}

/// Scope fields of one conflict candidate, without evidence values.
pub struct ConflictCandidate {
    pub id: Uuid,
    pub source_entity: String,
    pub target_entity: String,
    pub local_id: Uuid,
}

/// The only information a native card needs to open a recorded discrepancy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, sqlx::FromRow, utoipa::ToSchema)]
pub struct ConflictObjectLink {
    pub provider_id: Uuid,
    pub conflict_id: Uuid,
}

/// Durable scope of one addressed conflict, before its evidence is projected.
pub struct ConflictScope {
    pub domain_id: Uuid,
    pub source_entity: String,
    pub target_entity: String,
    pub local_id: Uuid,
}

pub(crate) struct DecisionScope {
    pub(crate) object: ConflictScope,
    pub(crate) retired_unlink_receipt: Option<DecisionReceipt>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ConflictDetail {
    pub conflict: ConflictSummary,
    /// The acknowledged per-field baseline at the time of the read.
    #[schema(value_type = Vec<Object>)]
    pub baseline: Vec<Value>,
    #[schema(value_type = Vec<Object>)]
    pub observation: Value,
    #[schema(value_type = Option<Object>)]
    pub state: Option<Value>,
    #[schema(value_type = Option<Object>)]
    pub binding: Option<Value>,
    pub active_mapping: Option<String>,
    pub allowed_decisions: Vec<Decision>,
    pub refused_decisions: Vec<RefusedDecision>,
    pub preview_token: String,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct RefusedDecision {
    pub decision: Decision,
    pub code: &'static str,
    pub message: &'static str,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct Preview {
    pub conflict_id: Uuid,
    pub reason: String,
    pub observation_revision: i64,
    pub mapping_fingerprint: String,
    pub ceilings: Ceilings,
    pub allowed_decisions: Vec<Decision>,
    pub refused_decisions: Vec<RefusedDecision>,
    #[schema(value_type = Vec<Object>)]
    pub observation: Value,
    pub preview_token: String,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct DecisionRequest {
    pub command_id: Uuid,
    pub decision: Decision,
    pub expected_revision: i64,
    pub expected_fingerprint: String,
    pub preview_token: String,
}

#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
pub struct DecisionReceipt {
    pub command_id: Uuid,
    pub conflict_id: Uuid,
    pub decision: Decision,
    /// `queued` records a decision, not confirmation of the remote write.
    pub outcome: String,
    pub resolved: bool,
    pub code: Option<String>,
    pub outbound_event_id: Option<Uuid>,
    pub preview_token: String,
}

struct Snapshot {
    local_row_exists: bool,
    state_revision: Option<i64>,
    state_generation: Option<i64>,
    state_lifecycle: Option<String>,
    external_id: Option<String>,
    active_mapping: Option<MappingRef>,
    /// The one enabled writable transport that currently speaks for the domain.
    active_transport: Option<Uuid>,
}

impl Snapshot {
    fn token(
        &self,
        conflict_id: Uuid,
        observation_revision: i64,
        fingerprint: &str,
        reason: &str,
        observation: &Value,
        ceilings: Ceilings,
        actor_id: Option<Uuid>,
    ) -> Result<String, AppError> {
        let bytes = serde_json::to_vec(&json!({
            "conflict_id": conflict_id,
            "observation_revision": observation_revision,
            "mapping_fingerprint": fingerprint,
            "reason": reason,
            "observation": observation,
            "state_revision": self.state_revision,
            "state_generation": self.state_generation,
            "state_lifecycle": self.state_lifecycle,
            "local_row_exists": self.local_row_exists,
            "external_id": self.external_id,
            "active_mapping": self.active_mapping.as_ref().map(MappingRef::to_wire),
            "read": ceilings.read,
            "write": ceilings.write,
            "delete": ceilings.delete,
            "link": ceilings.link,
            "actor": actor_id,
        }))
        .map_err(|_| AppError::Validation("sync_conflict:invalid_preview".into()))?;
        Ok(digest(&bytes))
    }
}

pub struct DecisionAuthority {
    authority: Arc<dyn PrincipalAuthority>,
    principal: CommitPrincipal,
}

impl DecisionAuthority {
    #[must_use]
    pub fn from_request(authority: Arc<dyn PrincipalAuthority>, request: RequestContext) -> Self {
        Self {
            authority,
            principal: CommitPrincipal::from(request),
        }
    }

    fn into_parts(self) -> (CommitPrincipal, Arc<dyn PrincipalAuthority>) {
        (self.principal, self.authority)
    }
}

struct DecisionContext<'a> {
    domain_id: Uuid,
    ceilings: Ceilings,
    actor_id: Option<Uuid>,
    actor_kind: &'a str,
}

#[derive(Serialize, Deserialize)]
pub(super) struct SiteDecisionActor {
    user_id: Uuid,
    method: String,
    token_id: Option<Uuid>,
    request_ip: Option<String>,
    correlation_id: String,
}

impl SiteDecisionActor {
    fn capture(principal: &CommitPrincipal, actor_id: Option<Uuid>) -> Result<Self, AppError> {
        let CommitPrincipal::User(request) = principal else {
            return Err(AppError::Forbidden(
                "sync_conflict:decision_actor_unavailable".into(),
            ));
        };
        let user_id = request
            .user_id
            .filter(|id| Some(*id) == actor_id && !id.is_nil())
            .ok_or_else(|| {
                AppError::Forbidden("sync_conflict:decision_actor_unavailable".into())
            })?;
        let token_id = match request.auth_method.as_str() {
            "api_token" => Some(
                request
                    .api_token_id
                    .as_deref()
                    .and_then(|id| Uuid::parse_str(id).ok())
                    .filter(|id| !id.is_nil())
                    .ok_or_else(|| {
                        AppError::Forbidden("sync_conflict:decision_token_unavailable".into())
                    })?,
            ),
            "session" | "oidc" => None,
            _ => {
                return Err(AppError::Forbidden(
                    "sync_conflict:decision_actor_unavailable".into(),
                ));
            }
        };
        Ok(Self {
            user_id,
            method: request.auth_method.clone(),
            token_id,
            request_ip: request.request_ip.clone(),
            correlation_id: request.correlation_id.clone(),
        })
    }

    pub(super) fn principal(&self) -> CommitPrincipal {
        let mut request = RequestContext::new(
            Some(self.user_id),
            self.method.clone(),
            self.request_ip.clone(),
            self.correlation_id.clone(),
            RequestAuth::default(),
        );
        request.api_token_id = self.token_id.map(|id| id.to_string());
        request.into()
    }
}

#[derive(Serialize, Deserialize)]
struct SiteDeliveryStamp {
    transport_id: Uuid,
    external_id: String,
    mapping_ref: String,
    revision: i64,
    generation: i64,
    actor: SiteDecisionActor,
}

pub(super) struct SiteKeepLocal {
    pub(super) revision: i64,
    pub(super) generation: i64,
    pub(super) fingerprint: String,
    pub(super) observation: Value,
    pub(super) actor: SiteDecisionActor,
}

/// An event's correlation is only a lookup key. The recorded decision, receipt
/// and current binding must name the same one-shot delivery.
pub(super) async fn site_keep_local_for_event(
    tx: &mut Transaction<'_, Postgres>,
    event: &OutboundEvent,
    binding: &InventoryBinding,
    mapping_ref: &MappingRef,
) -> Result<Option<SiteKeepLocal>, AppError> {
    let Some(command) = event
        .correlation_id
        .as_deref()
        .and_then(|key| key.strip_prefix("resolution:"))
    else {
        return Ok(None);
    };
    let stale = || AppError::Conflict("sync_conflict:stale_delivery".into());
    let command_id = Uuid::parse_str(command).map_err(|_| stale())?;
    let row = sqlx::query(
        "SELECT id, observation_revision, mapping_fingerprint, observation, decision_command, decision_result \
         FROM sync_live_conflict WHERE decision_command_id=$1 AND domain_id=$2 \
         AND source_entity=$3 AND local_id=$4 AND resolved_at IS NOT NULL FOR SHARE",
    )
    .bind(command_id).bind(binding.identity.domain_id).bind(binding.identity.entity.source_key())
    .bind(binding.local_id).fetch_optional(&mut **tx).await?.ok_or_else(stale)?;
    let command: Value = row.try_get("decision_command")?;
    let receipt: DecisionReceipt =
        serde_json::from_value(row.try_get("decision_result")?).map_err(|_| stale())?;
    let stamp: SiteDeliveryStamp =
        serde_json::from_value(command.get("site_delivery").cloned().ok_or_else(stale)?)
            .map_err(|_| stale())?;
    let observed_revision: i64 = row.try_get("observation_revision")?;
    let fingerprint: String = row.try_get("mapping_fingerprint")?;
    if receipt.command_id != command_id
        || receipt.conflict_id != row.try_get::<Uuid, _>("id")?
        || receipt.decision != Decision::KeepLocal
        || receipt.outcome != "queued"
        || !receipt.resolved
        || receipt.outbound_event_id != Some(event.id)
        || command.get("expected_revision").and_then(Value::as_i64) != Some(observed_revision)
        || command.get("expected_fingerprint").and_then(Value::as_str) != Some(fingerprint.as_str())
        || command.get("preview_token").and_then(Value::as_str)
            != Some(receipt.preview_token.as_str())
        || stamp.transport_id != event.source_id
        || stamp.external_id != binding.identity.external_id
        || stamp.mapping_ref != mapping_ref.to_wire()
        || Some(stamp.revision) != observed_revision.checked_add(1)
    {
        return Err(stale());
    }
    Ok(Some(SiteKeepLocal {
        revision: stamp.revision,
        generation: stamp.generation,
        fingerprint,
        observation: row.try_get("observation")?,
        actor: stamp.actor,
    }))
}

pub struct LiveConflictService {
    pool: PgPool,
}

// Conflict history can outlive a binding. Only a matching live binding proves
// that the addressed domain still owns the typed local object.
const CONFLICT_STATE_FROM: &str = "FROM sync_live_conflict c
    JOIN sync_live_state s USING (domain_id, source_entity, local_id)";
const LIVE_BINDING_JOIN: &str = "JOIN sync_inventory_binding b
      ON b.domain_id=s.domain_id AND b.source_entity=s.source_entity AND b.local_id=s.local_id
     AND b.target_entity=s.target_entity AND b.external_id=s.external_id AND s.lifecycle<>'retired'";

impl LiveConflictService {
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Follow one typed binding's unique local key and one open live-state slot.
    /// History without a recorded origin or from a different revision cannot
    /// address the current object.
    pub(crate) async fn object_link(
        &self,
        entity: InventoryEntity,
        local_id: Uuid,
    ) -> Result<Option<ConflictObjectLink>, AppError> {
        let sql = format!(
            "SELECT c.origin_provider_id AS provider_id, c.id AS conflict_id
             {CONFLICT_STATE_FROM} {LIVE_BINDING_JOIN}
             JOIN sync_provider p ON p.id=c.origin_provider_id AND p.domain_id=c.domain_id AND p.is_enabled
             WHERE b.target_entity=$1 AND b.local_id=$2 AND b.source_entity=$3
               AND c.resolved_at IS NULL
               AND c.origin_target_entity=b.target_entity AND c.origin_external_id=b.external_id
               AND c.observation_revision=s.sync_revision AND c.mapping_fingerprint=s.mapping_fingerprint"
        );
        Ok(sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(entity.target_key())
            .bind(local_id)
            .bind(entity.source_key())
            .fetch_optional(&self.pool)
            .await?)
    }

    /// Scope fields of every conflict in one domain, without evidence values.
    ///
    /// A source-bound read applies the caller's typed object visibility to these
    /// candidates before it projects a summary or paginates, so an invisible
    /// object contributes neither an id nor a count to the answer.
    pub async fn candidates(
        &self,
        domain_id: Uuid,
        resolved: Option<bool>,
    ) -> Result<Vec<ConflictCandidate>, AppError> {
        let sql = format!(
            "SELECT c.id,c.source_entity,c.local_id,b.target_entity \
             {CONFLICT_STATE_FROM} {LIVE_BINDING_JOIN} \
             WHERE c.domain_id=$1 AND ($2::bool IS NULL OR (c.resolved_at IS NOT NULL)=$2) \
             ORDER BY c.created_at DESC, c.id DESC"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(domain_id)
            .bind(resolved)
            .fetch_all(&self.pool)
            .await?;
        rows.iter()
            .map(|row| {
                Ok(ConflictCandidate {
                    id: row.try_get("id")?,
                    source_entity: row.try_get("source_entity")?,
                    target_entity: row.try_get("target_entity")?,
                    local_id: row.try_get("local_id")?,
                })
            })
            .collect()
    }

    /// The exact durable scope of one conflict, before its evidence is projected.
    pub async fn conflict_scope(
        &self,
        id: Uuid,
        domain_id: Uuid,
    ) -> Result<Option<ConflictScope>, AppError> {
        let sql = format!(
            "SELECT c.domain_id,c.source_entity,c.local_id,b.target_entity \
             {CONFLICT_STATE_FROM} {LIVE_BINDING_JOIN} \
             WHERE c.id=$1 AND c.domain_id=$2"
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .bind(domain_id)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(row_to_scope).transpose()
    }

    /// A retired binding can prove a receipt-only replay of the exact Unlink
    /// that retired it. It cannot authorize reads of evidence or a fresh write.
    pub(crate) async fn decision_scope(
        &self,
        id: Uuid,
        domain_id: Uuid,
        request: &DecisionRequest,
    ) -> Result<Option<DecisionScope>, AppError> {
        let sql = format!(
            "SELECT c.domain_id,c.source_entity,c.local_id,s.target_entity, \
                    b.local_id IS NOT NULL AS bound,c.decision_command_id,c.decision_command,c.decision_result \
             {CONFLICT_STATE_FROM} LEFT {LIVE_BINDING_JOIN} \
             WHERE c.id=$1 AND c.domain_id=$2 AND (b.local_id IS NOT NULL OR \
                 ($4::bool AND s.lifecycle='retired' AND s.external_id IS NOT NULL \
                  AND c.resolved_at IS NOT NULL AND c.decision_command_id=$3))"
        );
        let Some(row) = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .bind(domain_id)
            .bind(request.command_id)
            .bind(request.decision == Decision::Unlink)
            .fetch_optional(&self.pool)
            .await?
        else {
            return Ok(None);
        };
        let retired_unlink_receipt = if row.try_get::<bool, _>("bound")? {
            None
        } else {
            match replay(&row, request) {
                Ok(Some(receipt))
                    if receipt.conflict_id == id
                        && receipt.command_id == request.command_id
                        && receipt.decision == Decision::Unlink
                        && receipt.preview_token == request.preview_token
                        && receipt.outcome == "applied"
                        && receipt.resolved
                        && receipt.code.is_none()
                        && receipt.outbound_event_id.is_none() =>
                {
                    Some(receipt)
                }
                Ok(_) | Err(AppError::Conflict(_) | AppError::Validation(_)) => return Ok(None),
                Err(error) => return Err(error),
            }
        };
        Ok(Some(DecisionScope {
            object: row_to_scope(&row)?,
            retired_unlink_receipt,
        }))
    }

    /// Project the summaries for an already filtered, already paginated id page.
    pub async fn summaries(&self, ids: &[Uuid]) -> Result<Vec<ConflictSummary>, AppError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let sql = format!(
            "SELECT c.id,c.domain_id,'' AS provider_name,c.source_entity,c.local_id,c.reason,c.observation_revision,c.mapping_fingerprint,c.resolved_at,c.decision_command_id,c.created_at \
             {CONFLICT_STATE_FROM} {LIVE_BINDING_JOIN} WHERE c.id = ANY($1)"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(ids.to_vec())
            .fetch_all(&self.pool)
            .await?;
        let mut by_id: HashMap<Uuid, ConflictSummary> = HashMap::with_capacity(rows.len());
        for row in &rows {
            let summary = row_to_summary(row)?;
            by_id.insert(summary.id, summary);
        }
        Ok(ids.iter().filter_map(|id| by_id.remove(id)).collect())
    }

    pub async fn detail(
        &self,
        id: Uuid,
        ceilings: Ceilings,
        actor_id: Option<Uuid>,
    ) -> Result<ConflictDetail, AppError> {
        let mut connection = self.pool.acquire().await?;
        let row = load_conflict(&mut *connection, id).await?;
        let raw_observation: Value = row.try_get("observation")?;
        let observation_proven = observation_proves_presence(&raw_observation);
        let observation = mask_observation(raw_observation);
        let baseline = load_baseline(&mut *connection, &row).await?;
        let snapshot = snapshot(&mut *connection, &row).await?;
        let (allowed, refused) = decision_support(
            row.try_get("reason")?,
            snapshot.local_row_exists,
            snapshot.active_mapping.is_some(),
            ceilings,
            observation_proven,
        );
        let token = snapshot.token(
            row.try_get("id")?,
            row.try_get("observation_revision")?,
            row.try_get("mapping_fingerprint")?,
            row.try_get("reason")?,
            &observation,
            ceilings,
            actor_id,
        )?;
        Ok(ConflictDetail {
            conflict: row_to_summary(&row)?,
            baseline,
            observation,
            state: snapshot.state_lifecycle.as_ref().map(|lifecycle| {
                json!({
                    "revision": snapshot.state_revision,
                    "local_generation": snapshot.state_generation,
                    "lifecycle": lifecycle,
                })
            }),
            binding: snapshot.external_id.as_ref().map(|external_id| {
                json!({
                    "domain_id": row.try_get::<Uuid, _>("domain_id").ok(),
                    "source_entity": row.try_get::<String, _>("source_entity").ok(),
                    "external_id": external_id,
                    "local_id": row.try_get::<Uuid, _>("local_id").ok(),
                })
            }),
            active_mapping: snapshot.active_mapping.as_ref().map(MappingRef::to_wire),
            allowed_decisions: allowed,
            refused_decisions: refused,
            preview_token: token,
        })
    }

    pub async fn preview(
        &self,
        id: Uuid,
        ceilings: Ceilings,
        actor_id: Option<Uuid>,
    ) -> Result<Preview, AppError> {
        let mut connection = self.pool.acquire().await?;
        let row = load_conflict(&mut *connection, id).await?;
        let raw_observation: Value = row.try_get("observation")?;
        let observation_proven = observation_proves_presence(&raw_observation);
        let observation = mask_observation(raw_observation);
        let snapshot = snapshot(&mut *connection, &row).await?;
        let (allowed, refused) = decision_support(
            row.try_get("reason")?,
            snapshot.local_row_exists,
            snapshot.active_mapping.is_some(),
            ceilings,
            observation_proven,
        );
        let token = snapshot.token(
            row.try_get("id")?,
            row.try_get("observation_revision")?,
            row.try_get("mapping_fingerprint")?,
            row.try_get("reason")?,
            &observation,
            ceilings,
            actor_id,
        )?;
        Ok(Preview {
            conflict_id: row.try_get("id")?,
            reason: row.try_get("reason")?,
            observation_revision: row.try_get("observation_revision")?,
            mapping_fingerprint: row.try_get("mapping_fingerprint")?,
            ceilings,
            allowed_decisions: allowed,
            refused_decisions: refused,
            observation,
            preview_token: token,
        })
    }

    /// Apply one typed decision under the domain's writer lease and live
    /// principal authority.
    ///
    /// Both names come from the conflict's persisted row: the lease and the
    /// PostgreSQL domain lock use its durable domain, never the transport or the
    /// request, so two transports of one domain contend for one writer. The
    /// lease only fences; every authority check is re-resolved from durable
    /// state at admission and again at the commit boundary.
    pub async fn decide(
        &self,
        redis: ConnectionManager,
        authority: DecisionAuthority,
        id: Uuid,
        request: &DecisionRequest,
        ceilings: Ceilings,
        actor_id: Option<Uuid>,
        actor_kind: &str,
    ) -> Result<DecisionReceipt, AppError> {
        // A repeated command reads its durable receipt, so it takes no writer
        // slot and stays answerable while another writer holds the domain.
        let stored = sqlx::query(
            "SELECT domain_id, decision_command_id, decision_command, decision_result FROM sync_live_conflict WHERE id=$1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| AppError::NotFound("Sync conflict not found".into()))?;
        if let Some(receipt) = replay(&stored, request)? {
            return Ok(receipt);
        }

        let domain_id = stored.try_get("domain_id")?;
        let lease = DomainLease::acquire(
            redis,
            domain_id,
            piping_inventory_domain::config::constants::SYNC_LOCK_TTL_SECONDS as usize,
        )
        .await?;
        let context = DecisionContext {
            domain_id,
            ceilings,
            actor_id,
            actor_kind,
        };
        lease
            .run(|lease| async move {
                self.decide_locked(lease, authority, context, id, request)
                    .await
            })
            .await
    }

    async fn decide_locked(
        &self,
        lease: Arc<DomainLease>,
        authority: DecisionAuthority,
        context: DecisionContext<'_>,
        id: Uuid,
        request: &DecisionRequest,
    ) -> Result<DecisionReceipt, AppError> {
        let mut transaction = begin_domain_transaction(&self.pool, context.domain_id).await?;
        let row = sqlx::query(
            "SELECT c.*, '' AS provider_name FROM sync_live_conflict c WHERE c.id=$1 FOR UPDATE OF c",
        )
        .bind(id)
        .fetch_optional(&mut *transaction)
        .await?
        .ok_or_else(|| AppError::NotFound("Sync conflict not found".into()))?;
        // The row is locked only after its domain lock and must still belong to
        // the domain this writer leased.
        if row.try_get::<Uuid, _>("domain_id")? != context.domain_id {
            transaction.rollback().await?;
            return Err(AppError::Conflict("sync_conflict:domain_changed".into()));
        }

        match replay(&row, request) {
            Ok(None) => {}
            Ok(Some(receipt)) => {
                transaction.rollback().await?;
                return Ok(receipt);
            }
            Err(error) => {
                transaction.rollback().await?;
                return Err(error);
            }
        }

        let reused: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM sync_live_conflict WHERE decision_command_id=$1 AND id<>$2)",
        )
        .bind(request.command_id)
        .bind(id)
        .fetch_one(&mut *transaction)
        .await?;
        if reused {
            transaction.rollback().await?;
            return Err(AppError::Conflict(
                "sync_conflict:command_id_conflict".into(),
            ));
        }
        let observation: Value = row.try_get("observation")?;
        let masked = mask_observation(observation.clone());
        let snapshot = snapshot_tx(&mut transaction, &row).await?;
        let reason: String = row.try_get("reason")?;
        let revision: i64 = row.try_get("observation_revision")?;
        let fingerprint: String = row.try_get("mapping_fingerprint")?;
        if revision != request.expected_revision || fingerprint != request.expected_fingerprint {
            transaction.rollback().await?;
            return Err(AppError::Conflict("sync_conflict:stale_observation".into()));
        }
        let current = snapshot.token(
            id,
            revision,
            &fingerprint,
            &reason,
            &masked,
            context.ceilings,
            context.actor_id,
        )?;
        if current != request.preview_token {
            transaction.rollback().await?;
            return Err(AppError::Conflict("sync_conflict:stale_preview".into()));
        }
        let observation_proven = observation_proves_presence(&observation);
        let (_, refused) = decision_support(
            &reason,
            snapshot.local_row_exists,
            snapshot.active_mapping.is_some(),
            context.ceilings,
            observation_proven,
        );
        if let Some(refusal) = refused
            .iter()
            .find(|entry| entry.decision == request.decision)
        {
            // A refusal applies no effect, so it needs no writer authority; it
            // only records why the decision was not accepted.
            transaction.rollback().await?;
            let refused_audit = AuditEvent {
                id: Uuid::now_v7(),
                event_type: "sync.conflict.decision_refused".into(),
                actor_id: context.actor_id,
                actor_kind: context.actor_kind.to_string(),
                target_type: Some("sync_live_conflict".into()),
                target_id: Some(id),
                metadata: json!({
                    "domain_id": row.try_get::<Uuid, _>("domain_id")?,
                    "source_entity": row.try_get::<String, _>("source_entity")?,
                    "local_id": row.try_get::<Uuid, _>("local_id")?,
                    "reason": reason,
                    "decision": request.decision,
                    "command_id": request.command_id,
                    "code": refusal.code,
                }),
                created_at: Utc::now(),
            };
            insert_audit_event(&self.pool, &refused_audit).await?;
            return Ok(DecisionReceipt {
                command_id: request.command_id,
                conflict_id: id,
                decision: request.decision,
                outcome: "refused".into(),
                resolved: false,
                code: Some(refusal.code.to_string()),
                outbound_event_id: None,
                preview_token: current,
            });
        }

        let (principal, live) = authority.into_parts();
        let mut site_actor = if request.decision == Decision::KeepLocal {
            Some(SiteDecisionActor::capture(&principal, context.actor_id)?)
        } else {
            None
        };
        let mut site_delivery = None;
        let authorisation = PrincipalCommitAuthorisation::new(lease, live, principal);
        let local_id: Uuid = row.try_get("local_id")?;
        let source_entity: String = row.try_get("source_entity")?;
        let entity = InventoryEntity::from_source_key(&source_entity)
            .ok_or_else(|| AppError::Validation("sync_conflict:invalid_entity".into()))?;
        let Some(attributes) =
            bound_object_attributes(&mut transaction, entity, local_id, context.domain_id).await?
        else {
            // No live object means no current attributes to recheck, for every
            // decision including unlink.
            return Err(AppError::Conflict("sync_conflict:local_row_missing".into()));
        };
        ensure_decision_authority(&authorisation, request.decision, local_id, &attributes).await?;

        let event_id = match request.decision {
            Decision::Unlink => {
                let binding = load_binding(&mut transaction, &row).await?;
                let Some(binding) = binding else {
                    return Err(AppError::Conflict("sync_conflict:binding_missing".into()));
                };
                remove_binding(&mut transaction, &binding).await?;
                live_state::retire_local(
                    &mut transaction,
                    binding.identity.domain_id,
                    binding.identity.entity,
                    binding.local_id,
                )
                .await?;
                None
            }
            Decision::Rebaseline => {
                rebaseline(&mut transaction, &row, &observation).await?;
                None
            }
            Decision::KeepLocal => {
                if entity != InventoryEntity::Site {
                    return Err(AppError::Conflict(
                        "sync_conflict:keep_local_site_only".into(),
                    ));
                }
                let mapping = snapshot.active_mapping.clone().ok_or_else(|| {
                    AppError::Conflict("sync_conflict:mapping_unavailable".into())
                })?;
                let transport_id = snapshot.active_transport.ok_or_else(|| {
                    AppError::Conflict("sync_conflict:transport_unavailable".into())
                })?;
                let binding = load_binding(&mut transaction, &row)
                    .await?
                    .ok_or_else(|| AppError::Conflict("sync_conflict:binding_missing".into()))?;
                let generation = snapshot
                    .state_generation
                    .ok_or_else(|| AppError::Conflict("sync_conflict:stale_observation".into()))?;
                // A failed queued delivery must be able to record a new hold
                // without colliding with the resolved observation's unique key.
                let delivery_revision: i64 = sqlx::query_scalar(
                    "UPDATE sync_live_state SET sync_revision=sync_revision+1 \
                     WHERE domain_id=$1 AND source_entity=$2 AND local_id=$3 AND target_entity=$4 \
                     AND external_id=$5 AND sync_revision=$6 AND local_generation=$7 \
                     AND mapping_fingerprint=$8 AND lifecycle='active' RETURNING sync_revision",
                )
                .bind(context.domain_id)
                .bind(entity.source_key())
                .bind(local_id)
                .bind(entity.target_key())
                .bind(&binding.identity.external_id)
                .bind(revision)
                .bind(generation)
                .bind(&fingerprint)
                .fetch_optional(&mut *transaction)
                .await?
                .ok_or_else(|| AppError::Conflict("sync_conflict:stale_observation".into()))?;
                site_delivery = Some(SiteDeliveryStamp {
                    transport_id,
                    external_id: binding.identity.external_id.clone(),
                    mapping_ref: mapping.to_wire(),
                    revision: delivery_revision,
                    generation,
                    actor: site_actor.take().ok_or_else(|| {
                        AppError::Forbidden("sync_conflict:decision_actor_unavailable".into())
                    })?,
                });
                let event = OutboundEvent {
                    id: Uuid::now_v7(),
                    // The outbox is transport-scoped; the binding and live state
                    // remain domain-scoped.
                    source_id: transport_id,
                    resource_type: row.try_get("source_entity")?,
                    operation: "update".into(),
                    payload: json!({
                        "local_id": binding.local_id,
                        "mapping_version": mapping.to_wire(),
                    }),
                    status: OutboundEventStatus::Pending,
                    attempts: 0,
                    claim_id: None,
                    claim_generation: 0,
                    recovered: false,
                    next_attempt_at: None,
                    processed_at: None,
                    correlation_id: Some(format!("resolution:{}", request.command_id)),
                    last_error: None,
                    created_at: Utc::now(),
                };
                SqlxOutboundEventRepository::new(self.pool.clone())
                    .enqueue_in_transaction(&mut transaction, &event)
                    .await?;
                Some(event.id)
            }
            Decision::KeepRemote => {
                return Err(AppError::Conflict("sync_conflict:decision_refused".into()));
            }
            Decision::ConfirmDelete => {
                return Err(AppError::Conflict(
                    "sync_conflict:conditional_delete_unavailable".into(),
                ));
            }
        };

        let receipt = DecisionReceipt {
            command_id: request.command_id,
            conflict_id: id,
            decision: request.decision,
            outcome: if event_id.is_some() {
                "queued"
            } else {
                "applied"
            }
            .into(),
            resolved: true,
            code: None,
            outbound_event_id: event_id,
            preview_token: current,
        };
        let mut command = json!({
            "command_id": request.command_id.to_string(),
            "decision": request.decision,
            "expected_revision": request.expected_revision,
            "expected_fingerprint": request.expected_fingerprint,
            "preview_token": request.preview_token,
        });
        if let Some(stamp) = site_delivery {
            command["site_delivery"] = serde_json::to_value(stamp)?;
        }
        let stored_receipt = serde_json::to_value(&receipt)
            .map_err(|_| AppError::Validation("sync_conflict:invalid_receipt".into()))?;
        // Two concurrent commands for different conflicts may share one command
        // id; the unique index is the final fence, so map its violation to the
        // same typed refusal instead of surfacing a database error.
        let updated = match sqlx::query(
            "UPDATE sync_live_conflict SET resolved_at=now(), decision_command_id=$2, decision_command=$3, decision_result=$4 WHERE id=$1 AND resolved_at IS NULL",
        )
        .bind(id)
        .bind(request.command_id)
        .bind(&command)
        .bind(&stored_receipt)
        .execute(&mut *transaction)
        .await
        {
            Ok(result) => result.rows_affected(),
            Err(sqlx::Error::Database(error))
                if error.code().as_deref() == Some("23505") =>
            {
                transaction.rollback().await?;
                return Err(AppError::Conflict(
                    "sync_conflict:command_id_conflict".into(),
                ));
            }
            Err(error) => return Err(error.into()),
        };
        if updated != 1 {
            transaction.rollback().await?;
            return Err(AppError::Conflict("sync_conflict:already_decided".into()));
        }
        let audit = AuditEvent {
            id: Uuid::now_v7(),
            event_type: "sync.conflict.decided".into(),
            actor_id: context.actor_id,
            actor_kind: context.actor_kind.to_string(),
            target_type: Some("sync_live_conflict".into()),
            target_id: Some(id),
            metadata: json!({
                "domain_id": row.try_get::<Uuid, _>("domain_id")?,
                "source_entity": row.try_get::<String, _>("source_entity")?,
                "local_id": row.try_get::<Uuid, _>("local_id")?,
                "reason": reason,
                "decision": request.decision,
                "command_id": request.command_id,
                "outbound_event_id": event_id,
                "preview_token": receipt.preview_token,
            }),
            created_at: Utc::now(),
        };
        insert_audit_event(&mut *transaction, &audit).await?;
        if event_id.is_some() {
            authorisation.lock_commit_inputs(&mut transaction).await?;
            authorisation
                .ensure_reference_access(local_id, attributes.clone())
                .await?;
        }
        ensure_decision_authority(&authorisation, request.decision, local_id, &attributes).await?;
        transaction.commit().await?;
        Ok(receipt)
    }
}

/// The stored answer for a repeated command.
///
/// A receipt is returned for the exact command that produced it; any other
/// command on a decided conflict, or a decided conflict without its receipt,
/// stays a typed conflict instead of a second effect.
fn replay(
    row: &sqlx::postgres::PgRow,
    request: &DecisionRequest,
) -> Result<Option<DecisionReceipt>, AppError> {
    let Some(existing) = row.try_get::<Option<Uuid>, _>("decision_command_id")? else {
        return Ok(None);
    };
    let stored: Option<Value> = row.try_get("decision_command")?;
    let receipt: Option<Value> = row.try_get("decision_result")?;
    let command_id = request.command_id.to_string();
    let decision = serde_json::to_value(request.decision)
        .map_err(|_| AppError::Validation("sync_conflict:invalid_decision".into()))?;
    // A repeated command must be the exact stored command, not merely a reused
    // command id: a receipt for another decision must not be released under
    // rights checked for this request.
    let same = stored.as_ref().is_some_and(|value| {
        value.get("command_id").and_then(Value::as_str) == Some(command_id.as_str())
            && value.get("decision") == Some(&decision)
            && value.get("expected_revision").and_then(Value::as_i64)
                == Some(request.expected_revision)
            && value.get("expected_fingerprint").and_then(Value::as_str)
                == Some(request.expected_fingerprint.as_str())
            && value.get("preview_token").and_then(Value::as_str)
                == Some(request.preview_token.as_str())
    });
    if !same || existing != request.command_id {
        return Err(AppError::Conflict("sync_conflict:already_decided".into()));
    }
    match receipt {
        Some(receipt) => serde_json::from_value(receipt)
            .map(Some)
            .map_err(|_| AppError::Validation("sync_conflict:invalid_receipt".into())),
        None => Err(AppError::Conflict("sync_conflict:missing_receipt".into())),
    }
}

async fn ensure_decision_authority(
    authorisation: &dyn InventoryCommitAuthorisation,
    decision: Decision,
    local_id: Uuid,
    attributes: &Value,
) -> Result<(), AppError> {
    // Keep the independent Execute x Inventory admission (and the writer
    // fence) that the operation gate used to provide, but do not reintroduce
    // the attribute-blind collection Update/Delete check that refused an
    // object-only grant preview had allowed.
    authorisation.ensure_owned().await?;
    let (primary, secondary) = decision.actions();
    for action in [Some(primary), secondary].into_iter().flatten() {
        authorisation
            .ensure_mutation_access(action, local_id, attributes.clone())
            .await?;
    }
    Ok(())
}

fn row_to_scope(row: &sqlx::postgres::PgRow) -> Result<ConflictScope, AppError> {
    Ok(ConflictScope {
        domain_id: row.try_get("domain_id")?,
        source_entity: row.try_get("source_entity")?,
        target_entity: row.try_get("target_entity")?,
        local_id: row.try_get("local_id")?,
    })
}

fn row_to_summary(row: &sqlx::postgres::PgRow) -> Result<ConflictSummary, AppError> {
    Ok(ConflictSummary {
        id: row.try_get("id")?,
        domain_id: row.try_get("domain_id")?,
        provider_name: row.try_get("provider_name")?,
        source_entity: row.try_get("source_entity")?,
        local_id: row.try_get("local_id")?,
        reason: row.try_get("reason")?,
        observation_revision: row.try_get("observation_revision")?,
        mapping_fingerprint: row.try_get("mapping_fingerprint")?,
        resolved: row
            .try_get::<Option<chrono::DateTime<Utc>>, _>("resolved_at")?
            .is_some(),
        decision_command_id: row.try_get("decision_command_id")?,
        created_at: row.try_get("created_at")?,
    })
}

async fn load_conflict(
    connection: &mut sqlx::PgConnection,
    id: Uuid,
) -> Result<sqlx::postgres::PgRow, AppError> {
    let sql = format!(
        "SELECT c.*, '' AS provider_name {CONFLICT_STATE_FROM} {LIVE_BINDING_JOIN} WHERE c.id=$1"
    );
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(connection)
        .await?
        .ok_or_else(|| AppError::NotFound("Sync conflict not found".into()))
}

async fn snapshot(
    connection: &mut sqlx::PgConnection,
    row: &sqlx::postgres::PgRow,
) -> Result<Snapshot, AppError> {
    let domain_id: Uuid = row.try_get("domain_id")?;
    let source_entity: String = row.try_get("source_entity")?;
    let local_id: Uuid = row.try_get("local_id")?;
    let state = sqlx::query(
        "SELECT sync_revision,local_generation,lifecycle,external_id FROM sync_live_state WHERE domain_id=$1 AND source_entity=$2 AND local_id=$3",
    )
    .bind(domain_id)
    .bind(&source_entity)
    .bind(local_id)
    .fetch_optional(&mut *connection)
    .await?;
    let (state_revision, state_generation, state_lifecycle, external_id) = match state {
        Some(state) => (
            Some(state.try_get("sync_revision")?),
            Some(state.try_get("local_generation")?),
            Some(state.try_get("lifecycle")?),
            state.try_get::<String, _>("external_id").ok(),
        ),
        None => (None, None, None, None),
    };
    let active = active_transport_mapping(&mut *connection, domain_id).await?;
    let (active_transport, active_mapping) = match active {
        Some((transport, mapping)) => (Some(transport), Some(mapping)),
        None => (None, None),
    };
    let local_row_exists =
        match InventoryEntity::from_source_key(&source_entity).and_then(|entity| entity.table()) {
            Some(table) => {
                let statement = format!("SELECT EXISTS (SELECT 1 FROM {table} WHERE id=$1)");
                sqlx::query_scalar::<_, bool>(sqlx::AssertSqlSafe(statement.as_str()))
                    .bind(local_id)
                    .fetch_one(&mut *connection)
                    .await?
            }
            None => false,
        };
    Ok(Snapshot {
        local_row_exists,
        state_revision,
        state_generation,
        state_lifecycle,
        external_id,
        active_mapping,
        active_transport,
    })
}

async fn snapshot_tx(
    transaction: &mut Transaction<'_, Postgres>,
    row: &sqlx::postgres::PgRow,
) -> Result<Snapshot, AppError> {
    snapshot(&mut *transaction, row).await
}

async fn load_baseline(
    connection: &mut sqlx::PgConnection,
    row: &sqlx::postgres::PgRow,
) -> Result<Vec<Value>, AppError> {
    let domain_id: Uuid = row.try_get("domain_id")?;
    let source_entity: String = row.try_get("source_entity")?;
    let local_id: Uuid = row.try_get("local_id")?;
    let rows = sqlx::query(
        "SELECT source_field,local_present,local_value,remote_present,remote_value FROM sync_live_field WHERE domain_id=$1 AND source_entity=$2 AND local_id=$3 ORDER BY source_field",
    )
    .bind(domain_id)
    .bind(&source_entity)
    .bind(local_id)
    .fetch_all(connection)
    .await?;
    let mut baseline = Vec::with_capacity(rows.len());
    for row in rows {
        let name: String = row.try_get("source_field")?;
        let masked = {
            let name = name.to_ascii_lowercase();
            name.contains("custom_field") || name.contains("secret")
        };
        let local_present: bool = row.try_get("local_present")?;
        let remote_present: bool = row.try_get("remote_present")?;
        // The column is nullable: SQL NULL is an absent value, distinct from a
        // stored JSON null. Decode it as Option so absence does not fail the
        // whole baseline read; presence stays the separate authority.
        let local: Option<Value> = row.try_get("local_value")?;
        let remote: Option<Value> = row.try_get("remote_value")?;
        baseline.push(json!({
            "field": name,
            "local_present": local_present,
            "local": if masked { Value::Null } else { local.unwrap_or(Value::Null) },
            "remote_present": remote_present,
            "remote": if masked { Value::Null } else { remote.unwrap_or(Value::Null) },
            "masked": masked,
        }));
    }
    Ok(baseline)
}

async fn active_transport_mapping(
    connection: &mut sqlx::PgConnection,
    domain_id: Uuid,
) -> Result<Option<(Uuid, MappingRef)>, AppError> {
    let rows = sqlx::query(
        "SELECT p.id AS provider_id,mc.logical_id,mc.version_id \
         FROM sync_provider p \
         JOIN mapping_configurations mc ON mc.source_provider_id=p.id \
         WHERE p.domain_id=$1 AND p.provider_type='netbox' AND p.is_enabled \
           AND p.config->>'sync_mode'='bidirectional' \
           AND mc.target_provider_id IS NULL AND mc.status='active' AND mc.direction='bidirectional' \
         ORDER BY mc.version_id DESC, mc.logical_id LIMIT 2",
    )
    .bind(domain_id)
    .fetch_all(connection)
    .await?;
    if rows.len() != 1 {
        return Ok(None);
    }
    Ok(Some((
        rows[0].try_get("provider_id")?,
        MappingRef::new(
            rows[0].try_get("logical_id")?,
            rows[0].try_get("version_id")?,
        ),
    )))
}

async fn load_binding(
    transaction: &mut Transaction<'_, Postgres>,
    row: &sqlx::postgres::PgRow,
) -> Result<Option<InventoryBinding>, AppError> {
    let domain_id: Uuid = row.try_get("domain_id")?;
    let source_entity: String = row.try_get("source_entity")?;
    let entity = InventoryEntity::from_source_key(&source_entity)
        .ok_or_else(|| AppError::Validation("sync_conflict:invalid_entity".into()))?;
    let local_id: Uuid = row.try_get("local_id")?;
    let external_id: Option<String> = sqlx::query_scalar(
        "SELECT external_id FROM sync_inventory_binding WHERE domain_id=$1 AND source_entity=$2 AND local_id=$3",
    )
    .bind(domain_id)
    .bind(&source_entity)
    .bind(local_id)
    .fetch_optional(&mut **transaction)
    .await?;
    Ok(external_id.map(|external_id| InventoryBinding {
        identity: InventoryIdentity {
            domain_id,
            entity,
            external_id,
        },
        local_id,
    }))
}

/// Evidence a rebaseline may accept as the new baseline.
///
/// Both sides must carry a real boolean presence and their value slot. A real
/// `false` is a known absence and must carry JSON null, a present side may
/// carry a real null value, a masked value is still redacted only in the read
/// projection (the writer keeps the stored value), and a missing or non-boolean
/// flag is unproven. An empty observation proves nothing.
fn observation_proves_presence(observation: &Value) -> bool {
    let Some(fields) = observation.as_array() else {
        return false;
    };
    !fields.is_empty()
        && fields.iter().all(|field| {
            let named = field
                .get("field")
                .and_then(Value::as_str)
                .is_some_and(|name| !name.is_empty());
            let local_present = field.get("local_present").and_then(Value::as_bool);
            let remote_present = field.get("remote_present").and_then(Value::as_bool);
            let local = field.get("local");
            let remote = field.get("remote");
            named
                && match local_present {
                    Some(false) => local.is_some_and(Value::is_null),
                    Some(true) => local.is_some(),
                    None => false,
                }
                && match remote_present {
                    Some(false) => remote.is_some_and(Value::is_null),
                    Some(true) => remote.is_some(),
                    None => false,
                }
        })
}

fn decision_support(
    reason: &str,
    local_row_exists: bool,
    mapping_available: bool,
    ceilings: Ceilings,
    observation_proven: bool,
) -> (Vec<Decision>, Vec<RefusedDecision>) {
    let mut allowed = Vec::new();
    let mut refused = Vec::new();
    for decision in [
        Decision::Rebaseline,
        Decision::KeepLocal,
        Decision::KeepRemote,
        Decision::Unlink,
        Decision::ConfirmDelete,
    ] {
        match support(
            reason,
            decision,
            local_row_exists,
            mapping_available,
            ceilings,
            observation_proven,
        ) {
            Ok(()) => allowed.push(decision),
            Err((code, message)) => refused.push(RefusedDecision {
                decision,
                code,
                message,
            }),
        }
    }
    (allowed, refused)
}

fn support(
    reason: &str,
    decision: Decision,
    local_row_exists: bool,
    mapping_available: bool,
    ceilings: Ceilings,
    observation_proven: bool,
) -> Result<(), (&'static str, &'static str)> {
    const EVIDENCE: (&str, &str) = (
        "OBSERVATION_EVIDENCE_UNAVAILABLE",
        "The conflict observation does not prove a boolean presence for both sides with its value slot, so accepting it as the baseline could record an absent value.",
    );
    const CONDITIONAL: (&str, &str) = (
        "CONDITIONAL_DELETE_UNAVAILABLE",
        "No verified conditional-delete primitive: the remote record cannot be removed without risking another writer's change.",
    );
    const LOCAL_OWNER: (&str, &str) = (
        "CANONICAL_LOCAL_APPLY_NOT_IN_SCOPE",
        "Applying remote values to the native row belongs to the reconcile owner (PIP-470); this command does not bypass it.",
    );
    const NOT_APPLICABLE: (&str, &str) = (
        "DECISION_NOT_APPLICABLE",
        "This decision does not apply to the recorded conflict reason.",
    );
    const NO_LOCAL_ROW: (&str, &str) = (
        "LOCAL_ROW_MISSING",
        "The native row no longer exists, so this decision has no local evidence to apply.",
    );
    const NO_MAPPING: (&str, &str) = (
        "MAPPING_UNAVAILABLE",
        "No single active bidirectional mapping can carry this change.",
    );
    const NO_LINK: (&str, &str) = (
        "LINK_AUTHORITY_REQUIRED",
        "Detaching a binding requires both write and delete authority.",
    );
    const NO_WRITE: (&str, &str) = (
        "WRITE_AUTHORITY_REQUIRED",
        "This decision changes synchronization state and requires write authority.",
    );
    const NO_DELETE: (&str, &str) = (
        "DELETE_AUTHORITY_REQUIRED",
        "This decision requires delete authority.",
    );
    match (reason, decision) {
        (_, Decision::Unlink) => {
            if ceilings.link {
                Ok(())
            } else {
                Err(NO_LINK)
            }
        }
        ("manual_conflict" | "timestamp_ambiguous", Decision::Rebaseline) => {
            if !observation_proven {
                Err(EVIDENCE)
            } else if !ceilings.write {
                Err(NO_WRITE)
            } else if local_row_exists {
                Ok(())
            } else {
                Err(NO_LOCAL_ROW)
            }
        }
        ("manual_conflict" | "timestamp_ambiguous", Decision::KeepLocal) => {
            if !ceilings.write {
                Err(NO_WRITE)
            } else if !local_row_exists {
                Err(NO_LOCAL_ROW)
            } else if !mapping_available {
                Err(NO_MAPPING)
            } else {
                Ok(())
            }
        }
        (_, Decision::KeepRemote) => Err(LOCAL_OWNER),
        ("delete_versus_update" | "conditional_delete_unavailable", Decision::ConfirmDelete) => {
            if ceilings.delete {
                Err(CONDITIONAL)
            } else {
                Err(NO_DELETE)
            }
        }
        _ => Err(NOT_APPLICABLE),
    }
}

async fn rebaseline(
    transaction: &mut Transaction<'_, Postgres>,
    row: &sqlx::postgres::PgRow,
    observation: &Value,
) -> Result<(), AppError> {
    let domain_id: Uuid = row.try_get("domain_id")?;
    let source_entity: String = row.try_get("source_entity")?;
    let local_id: Uuid = row.try_get("local_id")?;
    let entity = InventoryEntity::from_source_key(&source_entity)
        .ok_or_else(|| AppError::Validation("sync_conflict:invalid_entity".into()))?;
    if !live_state::local_row_exists(transaction, entity, local_id).await? {
        return Err(AppError::Conflict("sync_conflict:local_row_missing".into()));
    }
    let fields = observation
        .as_array()
        .ok_or_else(|| AppError::Validation("sync_conflict:invalid_observation".into()))?;
    // Validate the whole evidence before the first UPDATE, so an unproven
    // presence can never be recorded as an absent value or leave a partial
    // baseline behind.
    if !observation_proves_presence(observation) {
        return Err(AppError::Conflict(
            "sync_conflict:observation_evidence_unavailable".into(),
        ));
    }
    for field in fields {
        let name = field
            .get("field")
            .and_then(Value::as_str)
            .ok_or_else(|| AppError::Validation("sync_conflict:invalid_observation".into()))?;
        let local_present = field
            .get("local_present")
            .and_then(Value::as_bool)
            .ok_or_else(|| {
                AppError::Conflict("sync_conflict:observation_evidence_unavailable".into())
            })?;
        let remote_present = field
            .get("remote_present")
            .and_then(Value::as_bool)
            .ok_or_else(|| {
                AppError::Conflict("sync_conflict:observation_evidence_unavailable".into())
            })?;
        let local = field.get("local").ok_or_else(|| {
            AppError::Conflict("sync_conflict:observation_evidence_unavailable".into())
        })?;
        let remote = field.get("remote").ok_or_else(|| {
            AppError::Conflict("sync_conflict:observation_evidence_unavailable".into())
        })?;
        sqlx::query(
            "UPDATE sync_live_field SET local_present=$4, local_value=$5, remote_present=$6, remote_value=$7 WHERE domain_id=$1 AND source_entity=$2 AND local_id=$3 AND source_field=$8",
        )
        .bind(domain_id)
        .bind(&source_entity)
        .bind(local_id)
        .bind(local_present)
        .bind(if local_present { Some(local) } else { None })
        .bind(remote_present)
        .bind(if remote_present { Some(remote) } else { None })
        .bind(name)
        .execute(&mut **transaction)
        .await?;
    }
    sqlx::query(
        "UPDATE sync_live_state SET sync_revision=sync_revision+1, acknowledged_generation=local_generation WHERE domain_id=$1 AND source_entity=$2 AND local_id=$3",
    )
    .bind(domain_id)
    .bind(&source_entity)
    .bind(local_id)
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

fn mask_observation(observation: Value) -> Value {
    let Value::Array(fields) = observation else {
        return observation;
    };
    Value::Array(
        fields
            .into_iter()
            .map(|mut field| {
                let masked = field
                    .get("field")
                    .and_then(Value::as_str)
                    .is_some_and(|name| {
                        let name = name.to_ascii_lowercase();
                        name.contains("custom_field") || name.contains("secret")
                    });
                if masked {
                    for key in ["local", "remote"] {
                        field[key] = Value::Null;
                    }
                    field["masked"] = Value::Bool(true);
                }
                field
            })
            .collect(),
    )
}
