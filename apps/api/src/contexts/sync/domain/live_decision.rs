//! Pure record-level decisions for live synchronization. This does not apply
//! writes or acknowledge a baseline; callers must do both transactionally.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::FieldKind;
use super::inventory_export::digest;
use super::inventory_sync::{
    LiveProjection, MappingConfigDocument, RemoteLiveProjection, SyncScope,
};
use super::mapping_configuration::ConflictMode;
use super::{FieldMapping, InventoryEntity, MappingDirection};
use piping_inventory_domain::errors::AppError;

/// Absence is distinct from an explicitly present JSON null.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Presence {
    Missing,
    Present(Value),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Baseline {
    pub fingerprint: String,
    pub local: Presence,
    pub remote: Presence,
}

#[derive(Debug, Clone)]
pub struct FieldObservation {
    pub fingerprint: String,
    pub baseline: Option<Baseline>,
    /// Both values must already use the same semantic representation.
    pub local: Presence,
    pub remote: Presence,
    pub local_modified: Option<DateTime<Utc>>,
    pub remote_modified: Option<DateTime<Utc>>,
    pub can_write_local: bool,
    pub can_write_remote: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldAction {
    Unchanged,
    Initialize,
    Converged,
    WriteLocal,
    WriteRemote,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldReason {
    BaselineUnknown,
    MappingChanged,
    ManualConflict,
    TimestampAmbiguous,
    DirectionUnavailable,
    DeleteVersusUpdate,
    ObservationMissing,
}

impl HoldReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BaselineUnknown => "baseline_unknown",
            Self::MappingChanged => "mapping_changed",
            Self::ManualConflict => "manual_conflict",
            Self::TimestampAmbiguous => "timestamp_ambiguous",
            Self::DirectionUnavailable => "direction_unavailable",
            Self::DeleteVersusUpdate => "delete_versus_update",
            Self::ObservationMissing => "observation_missing",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordDecision {
    Apply(BTreeMap<String, FieldAction>),
    Hold {
        field: Option<String>,
        reason: HoldReason,
    },
}

/// Selected mutations only; this is not evidence that either side was written.
#[derive(Debug, Clone)]
pub struct LiveRecordPlan {
    pub decision: RecordDecision,
    pub remote_patch: BTreeMap<String, Value>,
    pub local_source_fields: BTreeSet<String>,
}

pub fn plan_mapped_record(
    config: &MappingConfigDocument,
    entity: InventoryEntity,
    local: &LiveProjection,
    remote: &RemoteLiveProjection,
    baselines: &BTreeMap<String, Baseline>,
    local_modified: Option<DateTime<Utc>>,
    delete_versus_update: bool,
) -> Result<LiveRecordPlan, AppError> {
    let fields = observe_mapped_fields(config, entity, local, remote, baselines, local_modified)?;
    let decision = decide_record(config.conflict_mode, &fields, delete_versus_update);
    let mut remote_patch = BTreeMap::new();
    let mut local_source_fields = BTreeSet::new();
    if let RecordDecision::Apply(actions) = &decision {
        for (name, action) in actions {
            match action {
                FieldAction::WriteLocal => {
                    local_source_fields.insert(name.clone());
                }
                FieldAction::WriteRemote => {
                    let value = local.remote_values.get(name).ok_or_else(|| {
                        AppError::Conflict("live_decision:reverse_value_missing".into())
                    })?;
                    if let Some(existing) = remote_patch.insert(name.clone(), value.clone())
                        && existing != *value
                    {
                        return Err(AppError::Validation(
                            "live_decision:conflicting_reverse_field".into(),
                        ));
                    }
                    let mapping = config
                        .field_mappings
                        .iter()
                        .find(|field| {
                            field.source_field == *name
                                && config.entity_mappings.iter().any(|mapping| {
                                    mapping.id == field.entity_mapping_id
                                        && mapping.enabled
                                        && mapping.source_entity == entity.source_key()
                                        && mapping.target_entity == entity.target_key()
                                })
                        })
                        .ok_or_else(|| {
                            AppError::Validation("live_decision:invalid_mapping".into())
                        })?;
                    let field = entity.field(&mapping.target_field).ok_or_else(|| {
                        AppError::Validation("live_decision:invalid_target_field".into())
                    })?;
                    if let FieldKind::GenericReference {
                        source_type_field, ..
                    } = field.kind()
                    {
                        let value =
                            local.remote_values.get(source_type_field).ok_or_else(|| {
                                AppError::Conflict("live_decision:reverse_type_missing".into())
                            })?;
                        if let Some(existing) =
                            remote_patch.insert(source_type_field.into(), value.clone())
                            && existing != *value
                        {
                            return Err(AppError::Validation(
                                "live_decision:conflicting_reverse_type".into(),
                            ));
                        }
                    }
                }
                FieldAction::Unchanged | FieldAction::Initialize | FieldAction::Converged => {}
            }
        }
    }
    Ok(LiveRecordPlan {
        decision,
        remote_patch,
        local_source_fields,
    })
}

pub fn field_fingerprint(
    entity: InventoryEntity,
    mapping: &FieldMapping,
) -> Result<String, AppError> {
    let spec = entity
        .field(&mapping.target_field)
        .ok_or_else(|| AppError::Validation("live_state:invalid_field".into()))?
        .spec();
    let bytes = serde_json::to_vec(&(
        "target-values-with-typed-references",
        &mapping.source_field,
        &mapping.target_field,
        &mapping.forward_transform_json,
        &mapping.reverse_transform_json,
        format!("{spec:?}"),
    ))
    .map_err(|_| AppError::Validation("live_state:invalid_fingerprint".into()))?;
    Ok(digest(&bytes))
}

/// Assemble both event directions in the same target-value representation.
/// Modification times describe actual mutations, not when a worker read them.
pub fn observe_mapped_fields(
    config: &MappingConfigDocument,
    entity: InventoryEntity,
    local: &LiveProjection,
    remote: &RemoteLiveProjection,
    baselines: &BTreeMap<String, Baseline>,
    local_modified: Option<DateTime<Utc>>,
) -> Result<BTreeMap<String, FieldObservation>, AppError> {
    config
        .target_sync_request()
        .ensure_supported_for(SyncScope::LiveRecord)?;
    let binding = local
        .binding
        .as_ref()
        .ok_or_else(|| AppError::Conflict("live_decision:local_unbound".into()))?;
    if binding.local_id != local.local_id
        || binding.identity != remote.identity
        || remote.identity.domain_id != config.source_domain_id
        || remote.identity.entity != entity
    {
        return Err(AppError::Conflict(
            "live_decision:observation_identity_mismatch".into(),
        ));
    }
    let mappings: Vec<_> = config
        .entity_mappings
        .iter()
        .filter(|mapping| {
            mapping.enabled
                && mapping.source_entity == entity.source_key()
                && mapping.target_entity == entity.target_key()
        })
        .collect();
    let [mapping] = mappings.as_slice() else {
        return Err(AppError::Validation("live_decision:invalid_mapping".into()));
    };
    let presence =
        |value: Option<&Value>| value.cloned().map_or(Presence::Missing, Presence::Present);
    let mut observations = BTreeMap::new();
    let mut targets = std::collections::BTreeSet::new();
    for field in config
        .field_mappings
        .iter()
        .filter(|field| field.entity_mapping_id == mapping.id)
    {
        if entity.field(&field.target_field).is_none() || !targets.insert(&field.target_field) {
            return Err(AppError::Validation(
                "live_decision:invalid_target_field".into(),
            ));
        }
        let fingerprint = local
            .field_fingerprints
            .get(&field.source_field)
            .ok_or_else(|| {
                AppError::Conflict("live_decision:incomplete_local_projection".into())
            })?;
        if fingerprint != &field_fingerprint(entity, field)?
            || remote.field_fingerprints.get(&field.source_field) != Some(fingerprint)
        {
            return Err(AppError::Conflict(
                "live_decision:stale_mapping_projection".into(),
            ));
        }
        let observation = FieldObservation {
            fingerprint: fingerprint.clone(),
            baseline: baselines.get(&field.source_field).cloned(),
            local: presence(local.comparison_values.get(&field.target_field)),
            remote: presence(remote.values.get(&field.target_field)),
            local_modified,
            remote_modified: remote.modified_at,
            can_write_local: config.direction == MappingDirection::Bidirectional,
            can_write_remote: local.remote_values.contains_key(&field.source_field),
        };
        if observations
            .insert(field.source_field.clone(), observation)
            .is_some()
        {
            return Err(AppError::Validation(
                "live_decision:duplicate_source_field".into(),
            ));
        }
    }
    if observations.is_empty() {
        return Err(AppError::Validation(
            "live_decision:no_observed_fields".into(),
        ));
    }
    Ok(observations)
}

/// A hold is record-wide: no partial actions are returned to the caller.
pub fn decide_record(
    mode: ConflictMode,
    fields: &BTreeMap<String, FieldObservation>,
    delete_versus_update: bool,
) -> RecordDecision {
    if delete_versus_update {
        return RecordDecision::Hold {
            field: None,
            reason: HoldReason::DeleteVersusUpdate,
        };
    }
    let mut actions = BTreeMap::new();
    for (name, field) in fields {
        match decide_field(mode, field) {
            Ok(action) => {
                actions.insert(name.clone(), action);
            }
            Err(reason) => {
                return RecordDecision::Hold {
                    field: Some(name.clone()),
                    reason,
                };
            }
        }
    }
    RecordDecision::Apply(actions)
}

fn decide_field(mode: ConflictMode, field: &FieldObservation) -> Result<FieldAction, HoldReason> {
    if matches!(field.local, Presence::Missing) || matches!(field.remote, Presence::Missing) {
        return Err(HoldReason::ObservationMissing);
    }
    let Some(baseline) = &field.baseline else {
        return if observations_equal(&field.local, &field.remote) {
            Ok(FieldAction::Initialize)
        } else {
            Err(HoldReason::BaselineUnknown)
        };
    };
    if baseline.fingerprint != field.fingerprint {
        return Err(HoldReason::MappingChanged);
    }
    let local_changed = !observations_equal(&field.local, &baseline.local);
    let remote_changed = !observations_equal(&field.remote, &baseline.remote);
    let action = match (local_changed, remote_changed) {
        (false, false) => FieldAction::Unchanged,
        (true, false) => FieldAction::WriteRemote,
        (false, true) => FieldAction::WriteLocal,
        (true, true) if observations_equal(&field.local, &field.remote) => FieldAction::Converged,
        (true, true) => match mode {
            ConflictMode::SourceWins => FieldAction::WriteLocal,
            ConflictMode::TargetWins => FieldAction::WriteRemote,
            ConflictMode::FieldLevel => return Err(HoldReason::ManualConflict),
            ConflictMode::LastWriteWins => match (field.local_modified, field.remote_modified) {
                (Some(local), Some(remote)) if local > remote => FieldAction::WriteRemote,
                (Some(local), Some(remote)) if remote > local => FieldAction::WriteLocal,
                _ => return Err(HoldReason::TimestampAmbiguous),
            },
        },
    };
    match action {
        FieldAction::WriteLocal if !field.can_write_local => Err(HoldReason::DirectionUnavailable),
        FieldAction::WriteRemote if !field.can_write_remote => {
            Err(HoldReason::DirectionUnavailable)
        }
        _ => Ok(action),
    }
}

pub fn observations_equal(left: &Presence, right: &Presence) -> bool {
    match (left, right) {
        (Presence::Missing, Presence::Missing) => true,
        (Presence::Present(left), Presence::Present(right)) => values_equal(left, right),
        _ => false,
    }
}

fn values_equal(left: &Value, right: &Value) -> bool {
    if left == right {
        return true;
    }
    match (left, right) {
        (Value::Number(left), Value::Number(right)) => {
            match (
                decimal_identity(&left.to_string()),
                decimal_identity(&right.to_string()),
            ) {
                (Some(left), Some(right)) => left == right,
                _ => false,
            }
        }
        (Value::Array(left), Value::Array(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| values_equal(left, right))
        }
        (Value::Object(left), Value::Object(right)) => {
            left.len() == right.len()
                && left.iter().all(|(key, value)| {
                    right
                        .get(key)
                        .is_some_and(|right| values_equal(value, right))
                })
        }
        _ => false,
    }
}

/// Compare decimal coefficients/exponents, not float approximations or JSON
/// spelling. PostgreSQL JSONB preserves decimal scale, so a database round trip
/// must not turn an unchanged value into a conflict. This is comparison only:
/// persisted values and authored transform inputs retain their original form.
fn decimal_identity(number: &str) -> Option<(bool, String, i128)> {
    let negative = number.starts_with('-');
    let unsigned = number.strip_prefix('-').unwrap_or(number);
    let (coefficient, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((coefficient, exponent)) => (coefficient, exponent.parse::<i128>().ok()?),
        None => (unsigned, 0),
    };
    let fractional_digits = coefficient
        .split_once('.')
        .map_or(0, |(_, fraction)| fraction.len());
    let digits = coefficient.replace('.', "");
    let significant = digits.trim_start_matches('0');
    if significant.is_empty() {
        return Some((false, "0".into(), 0));
    }
    let normalized = significant.trim_end_matches('0');
    // Overflow cannot occur for a PostgreSQL numeric value. Refuse an
    // unrepresentable exponent rather than declare distinct values equal.
    let exponent = exponent
        .checked_sub(i128::try_from(fractional_digits).ok()?)?
        .checked_add(i128::try_from(significant.len() - normalized.len()).ok()?)?;
    Some((negative, normalized.into(), exponent))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use serde_json::json;

    fn present(value: Value) -> Presence {
        Presence::Present(value)
    }
    fn field(local: Presence, remote: Presence) -> FieldObservation {
        FieldObservation {
            fingerprint: "v1".into(),
            baseline: Some(Baseline {
                fingerprint: "v1".into(),
                local: present(json!(0)),
                remote: present(json!(0)),
            }),
            local,
            remote,
            local_modified: Utc.timestamp_opt(2, 0).single(),
            remote_modified: Utc.timestamp_opt(1, 0).single(),
            can_write_local: true,
            can_write_remote: true,
        }
    }
    fn run(mode: ConflictMode, field: FieldObservation) -> RecordDecision {
        decide_record(mode, &BTreeMap::from([("x".into(), field)]), false)
    }
    fn action(action: FieldAction) -> RecordDecision {
        RecordDecision::Apply(BTreeMap::from([("x".into(), action)]))
    }
    fn hold(reason: HoldReason) -> RecordDecision {
        RecordDecision::Hold {
            field: Some("x".into()),
            reason,
        }
    }

    #[test]
    fn absent_observation_never_clears_but_explicit_null_does() {
        assert_eq!(
            run(
                ConflictMode::SourceWins,
                field(present(json!(0)), Presence::Missing)
            ),
            hold(HoldReason::ObservationMissing)
        );
        assert_eq!(
            run(
                ConflictMode::SourceWins,
                field(Presence::Missing, present(json!(0)))
            ),
            hold(HoldReason::ObservationMissing)
        );
        assert_eq!(
            run(
                ConflictMode::SourceWins,
                field(present(json!(0)), present(Value::Null))
            ),
            action(FieldAction::WriteLocal)
        );
    }

    #[test]
    fn numeric_scale_and_exponent_do_not_create_conflicts() {
        for (local, remote) in [
            ("1", "1.000"),
            ("100", "1e2"),
            ("-0", "0.0"),
            ("0.00000000000000000001", "1e-20"),
            (
                "123456789012345678901234567890",
                "123456789012345678901234567890.00",
            ),
        ] {
            let local: Value = serde_json::from_str(local).expect("local number");
            let remote: Value = serde_json::from_str(remote).expect("remote number");
            let mut observation = field(present(local), present(remote));
            observation.baseline = None;
            assert_eq!(
                run(ConflictMode::FieldLevel, observation),
                action(FieldAction::Initialize)
            );
        }
        let number = |text: &str| serde_json::from_str::<Value>(text).expect("number");
        let mut unchanged = field(
            present(json!({"nested":[number("1.00")]})),
            present(json!({"nested":[1]})),
        );
        unchanged.baseline = Some(Baseline {
            fingerprint: "v1".into(),
            local: present(json!({"nested":[number("1e0")]})),
            remote: present(json!({"nested":[number("1.0")]})),
        });
        assert_eq!(
            run(ConflictMode::FieldLevel, unchanged),
            action(FieldAction::Unchanged)
        );
        for (left, right) in [
            ("9007199254740992", "9007199254740993"),
            ("0.10000000000000000001", "0.1"),
            ("1e-20", "1e-21"),
            ("1", "-1"),
        ] {
            let mut different = field(present(number(left)), present(number(right)));
            different.baseline = None;
            assert_eq!(
                run(ConflictMode::FieldLevel, different),
                hold(HoldReason::BaselineUnknown)
            );
        }
        assert!(!values_equal(&json!("1.0"), &json!(1)));
        assert!(!values_equal(&json!(true), &json!(1)));
        assert!(!values_equal(&json!([1, 2]), &json!([2, 1])));
    }

    #[test]
    fn modes_resolve_only_concurrent_divergence() {
        let both = field(present(json!(1)), present(json!(2)));
        assert_eq!(
            run(ConflictMode::SourceWins, both.clone()),
            action(FieldAction::WriteLocal)
        );
        assert_eq!(
            run(ConflictMode::TargetWins, both.clone()),
            action(FieldAction::WriteRemote)
        );
        assert_eq!(
            run(ConflictMode::LastWriteWins, both.clone()),
            action(FieldAction::WriteRemote)
        );
        assert_eq!(
            run(ConflictMode::FieldLevel, both),
            hold(HoldReason::ManualConflict)
        );
        assert_eq!(
            run(
                ConflictMode::SourceWins,
                field(present(json!(1)), present(json!(0)))
            ),
            action(FieldAction::WriteRemote)
        );
        assert_eq!(
            run(
                ConflictMode::FieldLevel,
                field(present(json!(1)), present(json!(1)))
            ),
            action(FieldAction::Converged)
        );
    }

    #[test]
    fn disjoint_edits_merge_and_hold_is_atomic() {
        let fields = BTreeMap::from([
            ("a".into(), field(present(json!(1)), present(json!(0)))),
            ("b".into(), field(present(json!(0)), present(json!(2)))),
        ]);
        assert_eq!(
            decide_record(ConflictMode::FieldLevel, &fields, false),
            RecordDecision::Apply(BTreeMap::from([
                ("a".into(), FieldAction::WriteRemote),
                ("b".into(), FieldAction::WriteLocal)
            ]))
        );
        assert_eq!(
            decide_record(ConflictMode::FieldLevel, &fields, true),
            RecordDecision::Hold {
                field: None,
                reason: HoldReason::DeleteVersusUpdate
            }
        );
    }

    #[test]
    fn unknown_presence_mapping_time_and_direction_are_safe() {
        let mut f = field(Presence::Missing, present(Value::Null));
        f.baseline = None;
        assert_eq!(
            run(ConflictMode::SourceWins, f.clone()),
            hold(HoldReason::ObservationMissing)
        );
        f.remote = Presence::Missing;
        assert_eq!(
            run(ConflictMode::FieldLevel, f),
            hold(HoldReason::ObservationMissing)
        );
        let mut f = field(present(json!(1)), present(json!(2)));
        f.fingerprint = "v2".into();
        assert_eq!(
            run(ConflictMode::TargetWins, f.clone()),
            hold(HoldReason::MappingChanged)
        );
        f.fingerprint = "v1".into();
        f.remote_modified = f.local_modified;
        assert_eq!(
            run(ConflictMode::LastWriteWins, f.clone()),
            hold(HoldReason::TimestampAmbiguous)
        );
        f.remote_modified = None;
        assert_eq!(
            run(ConflictMode::LastWriteWins, f.clone()),
            hold(HoldReason::TimestampAmbiguous)
        );
        f.can_write_remote = false;
        assert_eq!(
            run(ConflictMode::TargetWins, f),
            hold(HoldReason::DirectionUnavailable)
        );
    }
}
