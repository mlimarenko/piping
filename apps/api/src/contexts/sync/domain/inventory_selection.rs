//! Versioned pull object selection (PIP-486).
//!
//! A pull mapping may narrow which source records it keeps by explicit opaque
//! object ids and by typed field predicates. Selection is only a filter: an
//! enabled `EntityMapping` still admits the kind by its exact catalogue key
//! (PIP-A-19, no alias), and the existing `FieldMapping` direction and
//! authority still decide what is written. There is no second field
//! allow-list here.
//!
//! Compile binds a selection to one immutable mapping version and one source
//! catalogue. Evaluation fails closed:
//!
//! * include rules are conjunctive and exclude rules are disjunctive;
//! * a definite exclude beats a matching or undecidable include;
//! * a missing, null, unavailable or wrongly shaped value is undecidable, not
//!   a match, and absence is never read as an empty array;
//! * only [`SelectionOutcome::Included`] authorises a write.
//!
//! `config.source_domain_id` is the connection/cluster boundary. A record from
//! another domain is never selected, even when its opaque id is listed: two
//! providers may use the same id for different objects.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::inventory_sync::{MappingConfigDocument, SourceEntity, SourceIdentity, SourceRecord};
use super::mapping_configuration::MappingDirection;
use super::source_catalogue::{
    RelationCardinality, ScalarType, SourceCatalogue, SourceRecordId, SourceResourceSchema,
    SourceValueSchema,
};
use piping_inventory_domain::errors::AppError;

/// A versioned pull selection: per-kind narrowing rules.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PullSelection {
    /// Rules for one admitted source kind. A kind without an entry keeps every
    /// record its enabled entity mappings admit.
    #[serde(default)]
    pub filters: BTreeMap<SourceEntity, ObjectSelection>,
}

impl PullSelection {
    /// Fields the application must read to evaluate the rules for `entity`.
    ///
    /// Identity is not listed: it travels in [`SourceRecord::identity`]. Fields
    /// named by more than one rule are returned once, in lexical order.
    pub fn filter_fields<'a>(
        &'a self,
        entity: &SourceEntity,
    ) -> impl Iterator<Item = &'a str> + 'a {
        let fields: BTreeSet<&'a str> = self
            .filters
            .get(entity)
            .map(|selection| {
                selection
                    .include
                    .iter()
                    .chain(selection.exclude.iter())
                    .map(|predicate| predicate.field.as_str())
                    .collect()
            })
            .unwrap_or_default();
        fields.into_iter()
    }
}

/// Narrowing rules for one source kind.
///
/// An empty selection constrains nothing. `include_ids` is an allow-list of
/// exact opaque ids; `include` is a conjunction of field predicates over the
/// values the adapter emitted. `exclude_ids` and `exclude` are the disjunctive
/// counterparts. A definite exclusion wins over include and undecidable rules.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ObjectSelection {
    #[serde(default)]
    pub include_ids: BTreeSet<String>,
    #[serde(default)]
    pub exclude_ids: BTreeSet<String>,
    #[serde(default)]
    pub include: Vec<FieldPredicate>,
    #[serde(default)]
    pub exclude: Vec<FieldPredicate>,
}

/// One typed predicate over a declared source field.
///
/// At compilation exactly one of `equals` and `contains` must be set.
/// Draft operands may contain any JSON value; the source catalogue determines
/// which operands are executable. `equals` compares a scalar or one relation
/// id; `contains` compares an element of an array or a many-relation field.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FieldPredicate {
    pub field: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub equals: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contains: Option<Value>,
}

/// What a compiled selection decided for one record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SelectionOutcome {
    /// The record must be pulled.
    Included,
    /// The record must not be pulled.
    Excluded,
    /// The available evidence cannot decide; treat the record as not pulled.
    Unknown,
}

/// Why a record received its [`SelectionOutcome`].
///
/// Reasons omit predicate values. The decision's source identity still needs
/// the reader's inventory authorisation before it is disclosed.
///
/// The published schema is the serde representation: a `oneOf` keyed by
/// `reason`, carrying `field` only on the variants that name a rule. It
/// describes no predicate value and no source identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum SelectionReason {
    /// The kind has no selection and every admitted record is kept.
    Unfiltered,
    /// Every include rule matched and no exclude rule matched.
    Matched,
    /// The record belongs to a different configured source domain.
    SourceDomainMismatch,
    /// No enabled entity mapping admits the record's kind.
    EntityNotAdmitted,
    /// The opaque record id is outside the explicit include list.
    ObjectIdNotIncluded,
    /// The opaque record id is on the explicit exclude list.
    ObjectIdExcluded,
    /// An include predicate definitely did not match.
    IncludeNotMatched { field: String },
    /// An include predicate could not be decided from the record value.
    IncludeUnknown { field: String },
    /// An exclude predicate definitely matched.
    ExcludeMatched { field: String },
    /// No exclude predicate matched, but one could not be decided.
    ExcludeUnknown { field: String },
}

/// One evaluated record: identity, outcome and a value-free explanation.
///
/// This is an internal report value, not an API payload. It carries the raw
/// opaque source identity for correlation; publishing that identity requires
/// the caller's own authorisation, so the type deliberately has no wire
/// serialization of its own. [`SelectionReason`] names rules and fields, never
/// field values.
#[derive(Debug, Clone, PartialEq)]
pub struct SelectionDecision {
    pub outcome: SelectionOutcome,
    pub identity: SourceIdentity,
    pub reason: SelectionReason,
}

/// A selection bound to one mapping version and one source catalogue.
#[derive(Debug, Clone)]
pub struct CompiledPullSelection {
    source_domain_id: Uuid,
    admitted: BTreeSet<SourceEntity>,
    filters: BTreeMap<SourceEntity, CompiledObjectSelection>,
}

impl CompiledPullSelection {
    /// Validate and bind `config.selection` against the catalogue.
    ///
    /// Every filter must name a catalogue resource that an enabled entity
    /// mapping admits; every predicate must name a declared field whose value
    /// shape the catalogue defines. A mapping without a selection keeps every
    /// admitted record.
    pub fn compile(
        config: &MappingConfigDocument,
        catalogue: &SourceCatalogue,
    ) -> Result<Self, AppError> {
        let admitted = admitted_entities(config, catalogue);
        let Some(selection) = config.selection.as_ref() else {
            return Ok(Self {
                source_domain_id: config.source_domain_id,
                admitted,
                filters: BTreeMap::new(),
            });
        };
        if config.direction != MappingDirection::Pull {
            return Err(invalid("direction_not_pull"));
        }
        let mut filters = BTreeMap::new();
        for (entity, object_selection) in &selection.filters {
            let resource = catalogue
                .resource(entity)
                .ok_or_else(|| invalid(format!("unknown_entity:{entity}")))?;
            if !admitted.contains(entity) {
                return Err(invalid(format!("entity_not_enabled:{entity}")));
            }
            filters.insert(
                entity.clone(),
                CompiledObjectSelection::compile(entity, resource, object_selection)?,
            );
        }
        Ok(Self {
            source_domain_id: config.source_domain_id,
            admitted,
            filters,
        })
    }

    /// Decide one record against the bound version.
    #[must_use]
    pub fn evaluate(&self, record: &SourceRecord) -> SelectionDecision {
        let (outcome, reason) = self.decide(record);
        SelectionDecision {
            outcome,
            identity: record.identity.clone(),
            reason,
        }
    }

    fn decide(&self, record: &SourceRecord) -> (SelectionOutcome, SelectionReason) {
        if record.identity.source_domain_id != self.source_domain_id {
            return (
                SelectionOutcome::Excluded,
                SelectionReason::SourceDomainMismatch,
            );
        }
        if !self.admitted.contains(record.entity()) {
            return (
                SelectionOutcome::Excluded,
                SelectionReason::EntityNotAdmitted,
            );
        }
        match self.filters.get(record.entity()) {
            None => (SelectionOutcome::Included, SelectionReason::Unfiltered),
            Some(filters) => filters.decide(&record.identity.external_id, &record.fields),
        }
    }
}

/// Sources an enabled entity mapping admits.
///
/// The key in the adapter catalogue is opaque (PIP-A-19). Admission compares
/// the configured `source_entity` with the catalogue key exactly: no prefix
/// stripping, singular/plural folding or provider-specific alias.
fn admitted_entities(
    config: &MappingConfigDocument,
    catalogue: &SourceCatalogue,
) -> BTreeSet<SourceEntity> {
    catalogue
        .resources
        .iter()
        .filter(|resource| {
            config.entity_mappings.iter().any(|mapping| {
                mapping.enabled && mapping.source_entity.as_str() == resource.entity.as_str()
            })
        })
        .map(|resource| resource.entity.clone())
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
struct CompiledObjectSelection {
    include_ids: BTreeSet<String>,
    exclude_ids: BTreeSet<String>,
    include: Vec<CompiledPredicate>,
    exclude: Vec<CompiledPredicate>,
}

impl CompiledObjectSelection {
    fn compile(
        entity: &SourceEntity,
        resource: &SourceResourceSchema,
        selection: &ObjectSelection,
    ) -> Result<Self, AppError> {
        for id in selection
            .include_ids
            .iter()
            .chain(selection.exclude_ids.iter())
        {
            checked_object_id(entity, id)?;
        }
        let mut include = Vec::with_capacity(selection.include.len());
        for predicate in &selection.include {
            include.push(CompiledPredicate::compile(entity, resource, predicate)?);
        }
        let mut exclude = Vec::with_capacity(selection.exclude.len());
        for predicate in &selection.exclude {
            exclude.push(CompiledPredicate::compile(entity, resource, predicate)?);
        }
        Ok(Self {
            include_ids: selection.include_ids.clone(),
            exclude_ids: selection.exclude_ids.clone(),
            include,
            exclude,
        })
    }

    /// Exclude first, because a definite exclusion beats include and unknown.
    fn decide(
        &self,
        external_id: &str,
        fields: &Map<String, Value>,
    ) -> (SelectionOutcome, SelectionReason) {
        if self.exclude_ids.contains(external_id) {
            return (
                SelectionOutcome::Excluded,
                SelectionReason::ObjectIdExcluded,
            );
        }
        let mut undecided_exclude = None;
        for predicate in &self.exclude {
            match predicate.evaluate(fields) {
                MatchOutcome::Yes => {
                    return (
                        SelectionOutcome::Excluded,
                        SelectionReason::ExcludeMatched {
                            field: predicate.field.clone(),
                        },
                    );
                }
                MatchOutcome::Unknown => {
                    if undecided_exclude.is_none() {
                        undecided_exclude = Some(predicate.field.clone());
                    }
                }
                MatchOutcome::No => {}
            }
        }
        if !self.include_ids.is_empty() && !self.include_ids.contains(external_id) {
            return (
                SelectionOutcome::Excluded,
                SelectionReason::ObjectIdNotIncluded,
            );
        }
        let mut undecided_include = None;
        for predicate in &self.include {
            match predicate.evaluate(fields) {
                MatchOutcome::No => {
                    return (
                        SelectionOutcome::Excluded,
                        SelectionReason::IncludeNotMatched {
                            field: predicate.field.clone(),
                        },
                    );
                }
                MatchOutcome::Unknown => {
                    if undecided_include.is_none() {
                        undecided_include = Some(predicate.field.clone());
                    }
                }
                MatchOutcome::Yes => {}
            }
        }
        if let Some(field) = undecided_include {
            return (
                SelectionOutcome::Unknown,
                SelectionReason::IncludeUnknown { field },
            );
        }
        if let Some(field) = undecided_exclude {
            return (
                SelectionOutcome::Unknown,
                SelectionReason::ExcludeUnknown { field },
            );
        }
        (SelectionOutcome::Included, SelectionReason::Matched)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PredicateOperator {
    Equals,
    Contains,
}

#[derive(Debug, Clone, PartialEq)]
struct CompiledPredicate {
    field: String,
    operator: PredicateOperator,
    expected: MatchValue,
}

impl CompiledPredicate {
    fn compile(
        entity: &SourceEntity,
        resource: &SourceResourceSchema,
        predicate: &FieldPredicate,
    ) -> Result<Self, AppError> {
        let declared = resource
            .field(&predicate.field)
            .ok_or_else(|| invalid(format!("unknown_field:{entity}:{}", predicate.field)))?;
        let schema = comparable_schema(&declared.value);
        let (operator, expected) = match (&predicate.equals, &predicate.contains) {
            (Some(value), None) => (
                PredicateOperator::Equals,
                equals_value(entity, &predicate.field, schema, value)?,
            ),
            (None, Some(value)) => (
                PredicateOperator::Contains,
                contains_value(entity, &predicate.field, schema, value)?,
            ),
            _ => {
                return Err(invalid(format!(
                    "invalid_predicate:{entity}:{}:operator",
                    predicate.field
                )));
            }
        };
        Ok(Self {
            field: predicate.field.clone(),
            operator,
            expected,
        })
    }

    fn evaluate(&self, fields: &Map<String, Value>) -> MatchOutcome {
        let Some(value) = fields.get(&self.field) else {
            // Missing evidence is not an observed empty list.
            return MatchOutcome::Unknown;
        };
        if value.is_null() {
            return MatchOutcome::Unknown;
        }
        match self.operator {
            PredicateOperator::Equals => match_expected(&self.expected, value),
            PredicateOperator::Contains => match_contains(&self.expected, value),
        }
    }
}

/// Unwrap a declared choice set: the predicate compares the underlying value.
fn comparable_schema(mut schema: &SourceValueSchema) -> &SourceValueSchema {
    while let SourceValueSchema::Choice { value, .. } = schema {
        schema = value.as_ref();
    }
    schema
}

fn equals_value(
    entity: &SourceEntity,
    field: &str,
    schema: &SourceValueSchema,
    value: &Value,
) -> Result<MatchValue, AppError> {
    let expected = match schema {
        SourceValueSchema::Scalar { scalar } => scalar_value(*scalar, value),
        SourceValueSchema::Relation {
            cardinality: RelationCardinality::One,
            ..
        } => relation_value(value),
        _ => None,
    };
    expected.ok_or_else(|| invalid(format!("invalid_predicate:{entity}:{field}:equals")))
}

fn contains_value(
    entity: &SourceEntity,
    field: &str,
    schema: &SourceValueSchema,
    value: &Value,
) -> Result<MatchValue, AppError> {
    let expected = match schema {
        SourceValueSchema::Relation {
            cardinality: RelationCardinality::Many,
            ..
        } => relation_value(value),
        SourceValueSchema::Array { items: Some(items) } => match comparable_schema(items) {
            SourceValueSchema::Scalar { scalar } => scalar_value(*scalar, value),
            SourceValueSchema::Relation {
                cardinality: RelationCardinality::One,
                ..
            } => relation_value(value),
            _ => None,
        },
        _ => None,
    };
    expected.ok_or_else(|| invalid(format!("invalid_predicate:{entity}:{field}:contains")))
}

fn scalar_value(scalar: ScalarType, value: &Value) -> Option<MatchValue> {
    match scalar {
        ScalarType::Text => value.as_str().map(|raw| MatchValue::Text(raw.to_owned())),
        ScalarType::Integer => value.as_i64().map(MatchValue::Integer),
        // Exact `serde_json::Number` equality: the workspace enables
        // `arbitrary_precision`, so no value is collapsed through f64. Numeric
        // spellings are deliberately not normalised in this slice.
        ScalarType::Number => match value {
            Value::Number(number) => Some(MatchValue::Number(number.clone())),
            _ => None,
        },
        ScalarType::Boolean => value.as_bool().map(MatchValue::Boolean),
    }
}

fn relation_value(value: &Value) -> Option<MatchValue> {
    match value {
        Value::String(raw) => Some(MatchValue::Relation(RelationId::Text(raw.clone()))),
        Value::Number(number) => number
            .as_i64()
            .map(|id| MatchValue::Relation(RelationId::Integer(id))),
        _ => None,
    }
}

fn checked_object_id(entity: &SourceEntity, raw: &str) -> Result<(), AppError> {
    let invalid_id = || invalid(format!("invalid_object_id:{entity}"));
    if raw.trim() != raw {
        return Err(invalid_id());
    }
    SourceRecordId::new(raw)
        .map(|_| ())
        .map_err(|_| invalid_id())
}

fn invalid(code: impl Into<String>) -> AppError {
    AppError::Validation(format!("pull_selection:{}", code.into()))
}

#[derive(Debug, Clone, PartialEq)]
enum MatchValue {
    Text(String),
    Integer(i64),
    Number(serde_json::Number),
    Boolean(bool),
    Relation(RelationId),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RelationId {
    Text(String),
    Integer(i64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatchOutcome {
    Yes,
    No,
    Unknown,
}

fn match_expected(expected: &MatchValue, actual: &Value) -> MatchOutcome {
    match expected {
        MatchValue::Text(expected) => match actual.as_str() {
            Some(actual) if actual == expected => MatchOutcome::Yes,
            Some(_) => MatchOutcome::No,
            None => MatchOutcome::Unknown,
        },
        MatchValue::Integer(expected) => match actual.as_i64() {
            Some(actual) if actual == *expected => MatchOutcome::Yes,
            Some(_) => MatchOutcome::No,
            None => MatchOutcome::Unknown,
        },
        MatchValue::Number(expected) => match actual {
            // `Number` equality is exact, not `as_f64`: two distinct large
            // integers must never compare equal.
            Value::Number(actual) if actual == expected => MatchOutcome::Yes,
            Value::Number(_) => MatchOutcome::No,
            _ => MatchOutcome::Unknown,
        },
        MatchValue::Boolean(expected) => match actual.as_bool() {
            Some(actual) if actual == *expected => MatchOutcome::Yes,
            Some(_) => MatchOutcome::No,
            None => MatchOutcome::Unknown,
        },
        MatchValue::Relation(expected) => match_relation(expected, actual),
    }
}

fn match_contains(expected: &MatchValue, actual: &Value) -> MatchOutcome {
    let Some(items) = actual.as_array() else {
        return MatchOutcome::Unknown;
    };
    let mut undecided = false;
    for item in items {
        match match_expected(expected, item) {
            MatchOutcome::Yes => return MatchOutcome::Yes,
            MatchOutcome::Unknown => undecided = true,
            MatchOutcome::No => {}
        }
    }
    if undecided {
        MatchOutcome::Unknown
    } else {
        // An observed empty array is a definite non-match, unlike an absent one.
        MatchOutcome::No
    }
}

/// A relation value is a scalar id or a brief object carrying that id, the two
/// shapes the source adapters emit for projected relations.
fn match_relation(expected: &RelationId, actual: &Value) -> MatchOutcome {
    let Some(actual) = actual_relation_id(actual) else {
        return MatchOutcome::Unknown;
    };
    let equal = match (expected, actual) {
        (RelationId::Text(expected), RelationIdRef::Text(actual)) => expected.as_str() == actual,
        (RelationId::Integer(expected), RelationIdRef::Integer(actual)) => *expected == actual,
        // Same object spelled with another scalar type is never coerced.
        _ => return MatchOutcome::Unknown,
    };
    if equal {
        MatchOutcome::Yes
    } else {
        MatchOutcome::No
    }
}

enum RelationIdRef<'a> {
    Text(&'a str),
    Integer(i64),
}

fn actual_relation_id(value: &Value) -> Option<RelationIdRef<'_>> {
    match value {
        Value::String(raw) => Some(RelationIdRef::Text(raw)),
        Value::Number(number) => number.as_i64().map(RelationIdRef::Integer),
        Value::Object(map) => match map.get("id") {
            Some(Value::String(raw)) => Some(RelationIdRef::Text(raw)),
            Some(Value::Number(number)) => number.as_i64().map(RelationIdRef::Integer),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests;
