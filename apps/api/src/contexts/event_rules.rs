//! Inventory rule evaluation and native job delivery.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::api::event_object_visibility::EventObjectVisibility;
use crate::app::AppState;
use crate::contexts::playbooks::application::playbook_service::EventRunLaunch;
use piping_inventory_domain::access_control::domain::{Action, ResourceType};
use piping_inventory_domain::errors::{AppError, classify_sqlx_error_owned};

pub(crate) const MAX_CORRELATION_DEPTH: i32 = 3;
pub(crate) const RULE_WRITE_ACTIONS: [Action; 2] = [Action::Update, Action::Execute];
const BATCH_SIZE: i64 = 32;
const OPERATORS: &[&str] = &["eq", "ne", "in", "contains", "exists"];
const PROJECTION_FIELDS: &[&str] = &[
    "name",
    "status",
    "site_id",
    "region_id",
    "tenant_id",
    "role_id",
];
const EVENT_FIELDS: &[&str] = &["action", "object_type", "object_id"];

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct EventRuleCondition {
    pub field: String,
    pub operator: String,
    #[serde(default)]
    pub value: Value,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct EventRuleDryRunResponse {
    pub matched: bool,
    pub evaluated_conditions: usize,
    pub failed_condition_index: Option<usize>,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NativeJobAction {
    pub job_template_id: Uuid,
    pub service_principal_id: Uuid,
}

impl NativeJobAction {
    pub(crate) fn parse(config: Value) -> Result<Self, AppError> {
        let action: Self = serde_json::from_value(config).map_err(|_| {
            AppError::Validation(
                "native_job requires only job_template_id and service_principal_id UUIDs".into(),
            )
        })?;
        action.validate()?;
        Ok(action)
    }

    pub(crate) fn validate(&self) -> Result<(), AppError> {
        if self.job_template_id.is_nil() || self.service_principal_id.is_nil() {
            return Err(AppError::Validation(
                "Native job template and service principal UUIDs must not be nil".into(),
            ));
        }
        Ok(())
    }
}

pub(crate) fn validate_event_conditions(conditions: &[EventRuleCondition]) -> Result<(), AppError> {
    if conditions.len() > 32 {
        return Err(AppError::Validation(
            "event rule may contain at most 32 conditions".into(),
        ));
    }
    for condition in conditions {
        let field = condition.field.trim();
        if field.is_empty()
            || field.len() > 128
            || !field
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        {
            return Err(AppError::Validation("Invalid event condition field".into()));
        }
        let normalized = field.to_ascii_lowercase();
        if [
            "password",
            "secret",
            "token",
            "auth_key",
            "private_key",
            "encrypted",
            "credential",
            "custom_field_data",
        ]
        .iter()
        .any(|&blocked| normalized.contains(blocked))
        {
            return Err(AppError::Validation(
                "Event conditions cannot reference restricted attributes".into(),
            ));
        }
        if !OPERATORS.contains(&condition.operator.trim().to_ascii_lowercase().as_str()) {
            return Err(AppError::Validation(
                "Unsupported event condition operator".into(),
            ));
        }
    }
    Ok(())
}

pub(crate) fn validate_native_conditions(
    conditions: &[EventRuleCondition],
) -> Result<(), AppError> {
    validate_event_conditions(conditions)?;
    for condition in conditions {
        let field = condition.field.trim();
        if !PROJECTION_FIELDS.contains(&field) && !EVENT_FIELDS.contains(&field) {
            return Err(AppError::Validation(
                "Native job conditions must reference a supported event field".into(),
            ));
        }
    }
    Ok(())
}

/// The same evaluator is used by dry-run and dispatch, with different sample producers.
pub(crate) fn evaluate_rule_conditions(
    conditions: &[EventRuleCondition],
    sample: &Value,
) -> Result<EventRuleDryRunResponse, AppError> {
    validate_event_conditions(conditions)?;
    if !sample.is_object() {
        return Err(AppError::Validation(
            "Event sample must be a JSON object".into(),
        ));
    }
    for (idx, cond) in conditions.iter().enumerate() {
        let actual = cond
            .field
            .trim()
            .split('.')
            .try_fold(sample, |value, part| value.as_object()?.get(part));
        let matched = match cond.operator.trim().to_ascii_lowercase().as_str() {
            "exists" => actual.is_some_and(|value| !value.is_null()),
            "eq" => actual.is_some_and(|value| value == &cond.value),
            "ne" => actual.is_some_and(|value| value != &cond.value),
            "in" => cond
                .value
                .as_array()
                .is_some_and(|values| actual.is_some_and(|value| values.contains(value))),
            "contains" => match (actual, cond.value.as_str()) {
                (Some(Value::String(value)), Some(needle)) => value.contains(needle),
                (Some(Value::Array(values)), _) => values.contains(&cond.value),
                _ => false,
            },
            _ => false,
        };
        if !matched {
            return Ok(EventRuleDryRunResponse {
                matched: false,
                evaluated_conditions: idx + 1,
                failed_condition_index: Some(idx),
                detail: format!("Condition #{idx} did not match"),
            });
        }
    }
    Ok(EventRuleDryRunResponse {
        matched: true,
        evaluated_conditions: conditions.len(),
        failed_condition_index: None,
        detail: "All conditions matched".into(),
    })
}

pub(crate) fn delivery_idempotency_key(event_id: Uuid, rule_id: Uuid, action_type: &str) -> String {
    let input = format!("{event_id}:{rule_id}:{action_type}");
    hex::encode(Sha256::digest(input.as_bytes()))
}

#[derive(sqlx::FromRow)]
pub struct SourceEvent {
    id: Uuid,
    pub(crate) object_type: String,
    pub(crate) object_id: Uuid,
    pub(crate) action: String,
    actor_id: Option<String>,
    request_id: Option<String>,
    pub(crate) safe_projection: Option<Value>,
    correlation_depth: i32,
    created_at: DateTime<Utc>,
}

impl SourceEvent {
    pub(crate) fn initiator(&self) -> Result<Uuid, AppError> {
        self.actor_id
            .as_deref()
            .and_then(|actor| Uuid::parse_str(actor).ok())
            .filter(|actor| !actor.is_nil())
            .ok_or_else(|| AppError::Validation("Event initiator is missing".into()))
    }

    pub(crate) fn source_request_id(&self) -> Option<Uuid> {
        self.request_id
            .as_deref()
            .and_then(|id| Uuid::parse_str(id).ok())
    }

    fn condition_sample(&self) -> Value {
        let mut sample = json!({
            "action": self.action,
            "object_type": self.object_type,
            "object_id": self.object_id
        });
        for &field in PROJECTION_FIELDS {
            if let Some(value) = self.safe_projection.as_ref().and_then(|row| row.get(field))
                && !value.is_object()
                && !value.is_array()
            {
                sample[field] = value.clone();
            }
        }
        sample
    }
}

#[derive(sqlx::FromRow)]
struct ActiveRule {
    rule_id: Uuid,
    revision: i64,
    author_user_id: Uuid,
    template_id: Uuid,
    service_principal_id: Uuid,
    conditions: Value,
}

async fn event_visible_to_rule(
    state: &AppState,
    event: &SourceEvent,
    rule: &ActiveRule,
) -> Result<bool, AppError> {
    let playbooks = &state.services.playbooks;
    let author = playbooks
        .resolve_live_principal(Some(rule.author_user_id), None)
        .await?;
    for action in RULE_WRITE_ACTIONS {
        state
            .services
            .policy_evaluation
            .ensure_access_for_principal(&author, action, ResourceType::Inventory, None, None)
            .await?;
    }
    let execution_actor = playbooks
        .load_validated_service_principal(rule.service_principal_id)
        .await?;
    for principal in [&author, &execution_actor] {
        let mut visibility = EventObjectVisibility::for_principal(state, principal).await?;
        if !visibility
            .allows(
                state,
                &event.object_type,
                event.object_id,
                &event.action,
                event.safe_projection.as_ref(),
            )
            .await?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn authority_denied(error: &AppError) -> bool {
    matches!(
        error,
        AppError::Auth(_) | AppError::Forbidden(_) | AppError::NotFound(_)
    )
}

/// Evaluate a bounded batch of fresh inventory events and publish their native delivery rows.
pub async fn capture_native_deliveries(state: &AppState) -> Result<(), AppError> {
    let events = sqlx::query_as::<_, SourceEvent>(
        "SELECT id, object_type, object_id, action, actor_id, request_id, \
                safe_projection, correlation_depth, created_at \
           FROM inventory_event_outbox \
          WHERE native_job_eligible AND status = 'pending' AND correlation_depth < $1 \
          ORDER BY created_at, id LIMIT $2",
    )
    .bind(MAX_CORRELATION_DEPTH)
    .bind(BATCH_SIZE)
    .fetch_all(&state.db_pool)
    .await
    .map_err(classify_sqlx_error_owned)?;
    for event in events {
        capture_event(state, event).await?;
    }
    Ok(())
}

async fn capture_event(state: &AppState, event: SourceEvent) -> Result<(), AppError> {
    let rules = sqlx::query_as::<_, ActiveRule>(
        "SELECT id AS rule_id, revision, native_job_author_user_id AS author_user_id, \
                native_job_template_id AS template_id, native_job_service_principal_id AS service_principal_id, conditions \
           FROM inventory_event_rule \
          WHERE action_type = 'native_job' AND enabled AND native_job_activated_at < $1 \
            AND $2 = ANY(object_types) AND $3 = ANY(event_types) \
          ORDER BY id",
    )
    .bind(event.created_at)
    .bind(&event.object_type)
    .bind(&event.action)
    .fetch_all(&state.db_pool)
    .await
    .map_err(classify_sqlx_error_owned)?;
    let mut matches = Vec::new();
    if event.initiator().is_ok() {
        let mut sample = None;
        for rule in rules {
            let Ok(conditions) =
                serde_json::from_value::<Vec<EventRuleCondition>>(rule.conditions.clone())
            else {
                continue;
            };
            if validate_native_conditions(&conditions).is_err() {
                continue;
            }
            match event_visible_to_rule(state, &event, &rule).await {
                Ok(true) => {}
                Ok(false) => continue,
                Err(error) if authority_denied(&error) => continue,
                Err(error) => return Err(error),
            }
            if evaluate_rule_conditions(
                &conditions,
                sample.get_or_insert_with(|| event.condition_sample()),
            )?
            .matched
            {
                matches.push(rule);
            }
        }
    }

    // Claim the source event and publish its entire fan-out in the same transaction.
    // All external checks above are optimistic; the writes pin the evaluated rule revision.
    let mut tx = state.db_pool.begin().await?;
    let processed = sqlx::query(
        "UPDATE inventory_event_outbox \
            SET status = 'dispatched', dispatched_at = clock_timestamp(), attempts = attempts + 1 \
          WHERE id = $1 AND native_job_eligible AND status = 'pending'",
    )
    .bind(event.id)
    .execute(&mut *tx)
    .await?;
    if processed.rows_affected() == 0 {
        return Ok(());
    }
    for rule in matches {
        sqlx::query(
            "INSERT INTO inventory_event_delivery \
                 (event_id, rule_id, action_type, idempotency_key, principal_kind, principal_id, \
                  target_ref, correlation_depth, native_job_rule_revision) \
             SELECT $1, id, 'native_job', $2, 'service_principal', native_job_service_principal_id, \
                    native_job_template_id::text, $3, revision \
               FROM inventory_event_rule \
              WHERE id = $4 AND revision = $5 AND enabled AND action_type = 'native_job' \
                AND native_job_activated_at < $6 \
             ON CONFLICT DO NOTHING",
        )
        .bind(event.id)
        .bind(delivery_idempotency_key(event.id, rule.rule_id, "native_job"))
        .bind(event.correlation_depth + 1)
        .bind(rule.rule_id)
        .bind(rule.revision)
        .bind(event.created_at)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
struct NativeDelivery {
    delivery_id: Uuid,
    delivery_revision: i64,
    attempts: i32,
    delivery_depth: i32,
    #[sqlx(flatten)]
    event: SourceEvent,
    #[sqlx(flatten)]
    rule: ActiveRule,
}

/// Hand off eligible native deliveries to the existing playbook queue.
pub async fn dispatch_native_deliveries(state: &AppState) -> Result<(), AppError> {
    let deliveries = sqlx::query_as::<_, NativeDelivery>(
        "SELECT d.id AS delivery_id, d.native_job_rule_revision AS delivery_revision, \
                d.attempts, d.correlation_depth AS delivery_depth, \
                e.id, e.object_type, e.object_id, e.action, e.actor_id, e.request_id, \
                e.safe_projection, e.correlation_depth, e.created_at, \
                r.id AS rule_id, r.revision, r.native_job_author_user_id AS author_user_id, \
                r.native_job_template_id AS template_id, r.native_job_service_principal_id AS service_principal_id, r.conditions \
           FROM inventory_event_delivery d \
           JOIN inventory_event_outbox e ON e.id = d.event_id \
           JOIN inventory_event_rule r ON r.id = d.rule_id \
          WHERE d.action_type = 'native_job' AND d.status = 'queued' \
            AND d.native_job_rule_revision IS NOT NULL AND d.run_group_id IS NULL \
            AND d.attempts < d.max_attempts AND e.native_job_eligible \
          ORDER BY d.updated_at, d.id LIMIT $1",
    )
    .bind(BATCH_SIZE)
    .fetch_all(&state.db_pool)
    .await?;
    for delivery in deliveries {
        process_delivery(state, delivery).await?;
    }
    Ok(())
}

async fn process_delivery(state: &AppState, delivery: NativeDelivery) -> Result<(), AppError> {
    let NativeDelivery {
        delivery_id,
        delivery_revision,
        attempts,
        delivery_depth,
        event,
        rule,
    } = delivery;
    let launch = async {
        if delivery_revision != rule.revision
            || delivery_depth != event.correlation_depth + 1
            || delivery_depth > MAX_CORRELATION_DEPTH
        {
            return Err(AppError::Forbidden(
                "Event delivery is no longer authorized".into(),
            ));
        }
        if !event_visible_to_rule(state, &event, &rule).await? {
            return Err(AppError::Forbidden("Event source is not visible".into()));
        }
        let input = EventRunLaunch {
            delivery_id,
            rule_id: rule.rule_id,
            event_id: event.id,
            rule_revision: delivery_revision,
            template_id: rule.template_id,
            service_principal_id: rule.service_principal_id,
            author_user_id: rule.author_user_id,
            source_actor_id: event.initiator()?,
            source_request_id: event.source_request_id(),
            correlation_depth: delivery_depth,
        };
        state.services.playbooks.create_event_run_group(input).await
    }
    .await;
    match launch {
        Ok(()) | Err(AppError::DatabaseUnavailable(_)) => {}
        Err(error) => {
            let cause = if authority_denied(&error) {
                "launch_not_authorized"
            } else if matches!(error, AppError::Validation(_) | AppError::Conflict(_)) {
                "invalid_launch"
            } else {
                "launch_unavailable"
            };
            // Compare the attempt as well as the status so this failure cannot undo
            // another worker's successful dispatch, a cancel, or a newer retry.
            sqlx::query(
                "UPDATE inventory_event_delivery \
                    SET attempts = attempts + 1, \
                        status = CASE WHEN attempts + 1 >= max_attempts THEN 'dead_letter' ELSE 'failed' END, \
                        last_error = $3, last_status_code = NULL, updated_at = clock_timestamp() \
                  WHERE id = $1 AND attempts = $2 AND status = 'queued' AND run_group_id IS NULL",
            )
            .bind(delivery_id)
            .bind(attempts)
            .bind(cause)
            .execute(&state.db_pool)
            .await?;
        }
    }
    Ok(())
}
