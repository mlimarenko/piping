//! Provider-neutral source catalogue (PIP-465).
//!
//! A catalogue describes the resources a remote inventory source advertises and
//! the metadata required to read or write them. It carries no transport paths,
//! provider SDK types or numeric record identifiers: every adapter translates
//! its own descriptor into these schemas.
//!
//! Effective capability is the intersection of adapter support, the credential
//! grant, the selected rules and Piping policy. An unknown grant contributes no
//! capability and fails the request closed.

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::inventory_sync::{SourceEntity, SourcePage, SourceRecord};
use piping_inventory_domain::errors::AppError;

/// One neutral operation a source can perform.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SourceOperation {
    /// Read one record by its opaque external id.
    ReadOne,
    /// Read one page of records.
    ReadPage,
    /// Create a remote record.
    Create,
    /// Update a remote record.
    Update,
    /// Delete a remote record.
    Delete,
}

impl SourceOperation {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOne => "read_one",
            Self::ReadPage => "read_page",
            Self::Create => "create",
            Self::Update => "update",
            Self::Delete => "delete",
        }
    }

    #[must_use]
    pub fn is_read(self) -> bool {
        matches!(self, Self::ReadOne | Self::ReadPage)
    }

    /// Whether the operation changes the remote source.
    #[must_use]
    pub fn is_remote_mutation(self) -> bool {
        !self.is_read()
    }
}

/// How complete the observation behind a catalogue is.
///
/// This is a hint, not proof: only [`SourceCoverage::Complete`] may be used to
/// infer that a resource or record is absent. A partial or unknown read never
/// proves deletion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SourceCoverage {
    Complete,
    Partial,
    Unknown,
}

impl SourceCoverage {
    #[must_use]
    pub fn permits_absence_inference(self) -> bool {
        matches!(self, Self::Complete)
    }
}

/// Structural scalar kind declared by a source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScalarType {
    Text,
    Integer,
    Number,
    Boolean,
}

/// Whether a relation holds one or many targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RelationCardinality {
    One,
    Many,
}

/// One declared choice token and its source label.
///
/// The value is kept as JSON so numeric and boolean tokens survive unchanged.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct SourceChoice {
    #[schema(value_type = Object)]
    pub value: Value,
    pub label: String,
}

/// Constraints the source declares for a field.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct SourceFieldConstraints {
    #[schema(value_type = Option<Object>)]
    pub max_length: Option<Value>,
    #[schema(value_type = Option<Object>)]
    pub minimum: Option<Value>,
    #[schema(value_type = Option<Object>)]
    pub maximum: Option<Value>,
    pub pattern: Option<String>,
    #[schema(value_type = Option<Object>)]
    pub default: Option<Value>,
}

/// Typed value shape of one field.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SourceValueSchema {
    Scalar {
        scalar: ScalarType,
    },
    /// The element schema is `None` when the source declares only the array.
    Array {
        #[schema(no_recursion)]
        items: Option<Box<SourceValueSchema>>,
    },
    Object,
    Relation {
        target: SourceEntity,
        cardinality: RelationCardinality,
    },
    /// A declared choice set over another value shape, such as a relation.
    Choice {
        choices: Vec<SourceChoice>,
        #[schema(no_recursion)]
        value: Box<SourceValueSchema>,
    },
    /// A declaration the adapter could not classify. It is preserved verbatim;
    /// consumers must not guess a concrete type.
    Unknown {
        declared_type: String,
    },
}

/// One neutral field declaration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct SourceFieldSchema {
    pub name: String,
    pub value: SourceValueSchema,
    pub required: bool,
    pub nullable: bool,
    pub read_only: bool,
    pub constraints: SourceFieldConstraints,
    /// Unit declared by the source. `None` means the adapter has no declaration;
    /// it never means the source defaulted to a unit.
    pub unit: Option<String>,
    pub description: String,
}

impl SourceFieldSchema {
    /// Check presence and null against the declared metadata.
    ///
    /// `None` is a missing value; `Some(Value::Null)` is an explicit null. A
    /// required field may not be missing and a non-nullable field may not receive
    /// an explicit null.
    pub fn validate_presence(&self, value: Option<&Value>) -> Result<(), SourceValueError> {
        if value.is_none() && self.required {
            return Err(SourceValueError::MissingRequiredField {
                field: self.name.clone(),
            });
        }
        if matches!(value, Some(Value::Null)) && !self.nullable {
            return Err(SourceValueError::NullNotAllowed {
                field: self.name.clone(),
            });
        }
        Ok(())
    }
}

/// One neutral resource declaration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct SourceResourceSchema {
    /// Opaque source identity. The catalogue never parses its segments.
    pub entity: SourceEntity,
    pub operations: BTreeSet<SourceOperation>,
    /// Adapter operation tokens with no neutral equivalent, preserved verbatim
    /// as evidence. They never grant capability.
    pub unmapped_operations: BTreeSet<String>,
    pub fields: Vec<SourceFieldSchema>,
    /// Event model declared by the source. `None` means the adapter has no
    /// declaration; it is never inferred from the resource name.
    pub event_model: Option<String>,
}

impl SourceResourceSchema {
    #[must_use]
    pub fn field(&self, name: &str) -> Option<&SourceFieldSchema> {
        self.fields.iter().find(|field| field.name == name)
    }

    /// Resolve the effective capability for this resource.
    ///
    /// Adapter support is intersected with every grant. An [`AccessGrant::Unknown`]
    /// layer contributes no capability and fails the resolution closed.
    pub fn effective_capability(
        &self,
        credential: &CapabilityGrant,
        rule_selection: &CapabilityGrant,
        piping_policy: &CapabilityGrant,
    ) -> Result<EffectiveCapability, SourceCapabilityError> {
        let mut operations = self.operations.clone();
        let mut fields: BTreeSet<String> =
            self.fields.iter().map(|field| field.name.clone()).collect();
        for (layer, grant) in [
            (CapabilityLayer::Credential, credential),
            (CapabilityLayer::RuleSelection, rule_selection),
            (CapabilityLayer::PipingPolicy, piping_policy),
        ] {
            let allowed_operations = grant
                .operations
                .allowed()
                .ok_or(SourceCapabilityError::UnknownGrant { layer })?;
            operations.retain(|operation| allowed_operations.contains(operation));
            let allowed_fields = grant
                .fields
                .allowed()
                .ok_or(SourceCapabilityError::UnknownGrant { layer })?;
            fields.retain(|field| allowed_fields.contains(field));
        }
        let read_only_fields = self
            .fields
            .iter()
            .filter(|field| field.read_only)
            .map(|field| field.name.clone())
            .collect();
        Ok(EffectiveCapability {
            operations,
            fields,
            read_only_fields,
        })
    }

    /// Build a read-one request only after the capability admits the operation
    /// and every requested field.
    pub fn read_one_request<'a>(
        &self,
        capability: &EffectiveCapability,
        id: &SourceRecordId,
        fields: impl IntoIterator<Item = &'a str>,
    ) -> Result<SourceReadOneRequest, SourceCapabilityError> {
        let fields: BTreeSet<String> = fields.into_iter().map(str::to_owned).collect();
        capability.ensure_request(SourceOperation::ReadOne, fields.iter().map(String::as_str))?;
        Ok(SourceReadOneRequest {
            entity: self.entity.clone(),
            id: id.clone(),
            fields,
        })
    }

    /// Build a read-page request only after the capability admits the operation
    /// and every requested field.
    pub fn read_page_request<'a>(
        &self,
        capability: &EffectiveCapability,
        fields: impl IntoIterator<Item = &'a str>,
        cursor: Option<String>,
    ) -> Result<SourceReadPageRequest, SourceCapabilityError> {
        let fields: BTreeSet<String> = fields.into_iter().map(str::to_owned).collect();
        capability.ensure_request(SourceOperation::ReadPage, fields.iter().map(String::as_str))?;
        Ok(SourceReadPageRequest {
            entity: self.entity.clone(),
            fields,
            cursor,
        })
    }
}

/// A whole catalogue with its observation coverage hint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct SourceCatalogue {
    pub resources: Vec<SourceResourceSchema>,
    pub coverage: SourceCoverage,
}

impl SourceCatalogue {
    #[must_use]
    pub fn resource(&self, entity: &SourceEntity) -> Option<&SourceResourceSchema> {
        self.resources
            .iter()
            .find(|resource| &resource.entity == entity)
    }

    /// Whether a resource missing from this catalogue proves that the source no
    /// longer has it.
    #[must_use]
    pub fn absence_is_authoritative(&self) -> bool {
        self.coverage.permits_absence_inference()
    }
}

/// One allow-list layer. `Unknown` is not an empty grant: it is absent evidence
/// and contributes no capability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AccessGrant<T: Ord> {
    Known { allowed: BTreeSet<T> },
    Unknown,
}

impl<T: Ord> Default for AccessGrant<T> {
    fn default() -> Self {
        Self::Unknown
    }
}

impl<T: Ord> AccessGrant<T> {
    #[must_use]
    pub fn known(allowed: impl IntoIterator<Item = T>) -> Self {
        Self::Known {
            allowed: allowed.into_iter().collect(),
        }
    }

    /// `None` means the layer has no trustworthy allow-list.
    #[must_use]
    pub fn allowed(&self) -> Option<&BTreeSet<T>> {
        match self {
            Self::Known { allowed } => Some(allowed),
            Self::Unknown => None,
        }
    }
}

/// The owner of one capability layer, used to name a fail-closed denial.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapabilityLayer {
    Credential,
    RuleSelection,
    PipingPolicy,
}

impl CapabilityLayer {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Credential => "credential",
            Self::RuleSelection => "rule_selection",
            Self::PipingPolicy => "piping_policy",
        }
    }
}

impl fmt::Display for CapabilityLayer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One grant that participates in the effective-capability intersection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CapabilityGrant {
    pub operations: AccessGrant<SourceOperation>,
    pub fields: AccessGrant<String>,
}

impl CapabilityGrant {
    #[must_use]
    pub fn new(operations: AccessGrant<SourceOperation>, fields: AccessGrant<String>) -> Self {
        Self { operations, fields }
    }

    /// A layer that has declared nothing. Resolving it fails closed.
    #[must_use]
    pub fn unknown() -> Self {
        Self::default()
    }
}

/// The capability that survived every layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveCapability {
    operations: BTreeSet<SourceOperation>,
    fields: BTreeSet<String>,
    read_only_fields: BTreeSet<String>,
}

impl EffectiveCapability {
    #[must_use]
    pub fn operations(&self) -> &BTreeSet<SourceOperation> {
        &self.operations
    }

    #[must_use]
    pub fn fields(&self) -> &BTreeSet<String> {
        &self.fields
    }

    #[must_use]
    pub fn read_only_fields(&self) -> &BTreeSet<String> {
        &self.read_only_fields
    }

    #[must_use]
    pub fn allows_operation(&self, operation: SourceOperation) -> bool {
        self.operations.contains(&operation)
    }

    #[must_use]
    pub fn allows_field(&self, field: &str) -> bool {
        self.fields.contains(field)
    }

    /// Reject a remote mutation before any side effect when the operation or a
    /// requested field is not allowed. Read-only fields are denied for mutations.
    pub fn ensure_request<'a>(
        &self,
        operation: SourceOperation,
        fields: impl IntoIterator<Item = &'a str>,
    ) -> Result<(), SourceCapabilityError> {
        if !self.allows_operation(operation) {
            return Err(SourceCapabilityError::UnsupportedOperation { operation });
        }
        for field in fields {
            if !self.allows_field(field) {
                return Err(SourceCapabilityError::UnsupportedField {
                    field: field.to_owned(),
                });
            }
            if operation.is_remote_mutation() && self.read_only_fields.contains(field) {
                return Err(SourceCapabilityError::ReadOnlyField {
                    field: field.to_owned(),
                });
            }
        }
        Ok(())
    }

    #[must_use]
    pub fn ensure_operation(
        &self,
        operation: SourceOperation,
    ) -> Result<(), SourceCapabilityError> {
        self.ensure_request(operation, std::iter::empty())
    }

    #[must_use]
    pub fn ensure_field(&self, field: &str) -> Result<(), SourceCapabilityError> {
        if self.allows_field(field) {
            Ok(())
        } else {
            Err(SourceCapabilityError::UnsupportedField {
                field: field.to_owned(),
            })
        }
    }
}

/// Why a capability request was denied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceCapabilityError {
    /// One layer has no trustworthy allow-list; nothing is granted.
    UnknownGrant {
        layer: CapabilityLayer,
    },
    UnsupportedOperation {
        operation: SourceOperation,
    },
    UnsupportedField {
        field: String,
    },
    /// A read-only field was requested for a remote mutation.
    ReadOnlyField {
        field: String,
    },
}

impl fmt::Display for SourceCapabilityError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownGrant { layer } => {
                write!(formatter, "capability grant is unknown for {layer}")
            }
            Self::UnsupportedOperation { operation } => {
                write!(
                    formatter,
                    "operation '{}' is not supported",
                    operation.as_str()
                )
            }
            Self::UnsupportedField { field } => {
                write!(formatter, "field '{field}' is not supported")
            }
            Self::ReadOnlyField { field } => {
                write!(formatter, "field '{field}' is read-only")
            }
        }
    }
}

impl std::error::Error for SourceCapabilityError {}

/// Why a field value is not acceptable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceValueError {
    MissingRequiredField { field: String },
    NullNotAllowed { field: String },
}

impl fmt::Display for SourceValueError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingRequiredField { field } => {
                write!(formatter, "required field '{field}' is missing")
            }
            Self::NullNotAllowed { field } => {
                write!(formatter, "field '{field}' is not nullable")
            }
        }
    }
}

impl std::error::Error for SourceValueError {}

/// Opaque identity of one record inside its source resource.
///
/// The engine never parses it. Numeric NetBox ids, provider UUIDs and future
/// opaque tokens all travel as the same unchecked spelling; only the adapter
/// that produced it interprets the value.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SourceRecordId(String);

impl SourceRecordId {
    pub fn new(raw: impl Into<String>) -> Result<Self, AppError> {
        let raw = raw.into();
        if raw.trim().is_empty() || raw.len() > 256 {
            return Err(AppError::Validation(
                "source record id must be a non-empty opaque key".to_string(),
            ));
        }
        Ok(Self(raw))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SourceRecordId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// One admitted read-one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceReadOneRequest {
    pub entity: SourceEntity,
    pub id: SourceRecordId,
    pub fields: BTreeSet<String>,
}

/// One admitted read-page request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceReadPageRequest {
    pub entity: SourceEntity,
    pub fields: BTreeSet<String>,
    pub cursor: Option<String>,
}

/// Build the credential grant for one adapter catalogue.
///
/// `remote_writes` reflects the connection's declared authority, not the user's
/// intent: a read-only connection declares reads only and therefore needs no
/// remote-write capability for a pull.
#[must_use]
pub fn credential_grant_for(
    resources: &[SourceResourceSchema],
    remote_writes: bool,
) -> CapabilityGrant {
    let mut operations = BTreeSet::from([SourceOperation::ReadOne, SourceOperation::ReadPage]);
    if remote_writes {
        operations.extend([
            SourceOperation::Create,
            SourceOperation::Update,
            SourceOperation::Delete,
        ]);
    }
    CapabilityGrant::new(
        AccessGrant::known(operations),
        AccessGrant::known(
            resources
                .iter()
                .flat_map(|resource| resource.fields.iter().map(|field| field.name.clone())),
        ),
    )
}

/// The engine's own policy layer.
///
/// The engine admits remote create/update. Delete is deliberately absent: the
/// canonical base has no qualified conditional-DELETE primitive and no durable
/// hold owner, so a delete request is refused before any HTTP call until the
/// PIP-466/schema port provides that owner.
#[must_use]
pub fn piping_policy_grant(resources: &[SourceResourceSchema]) -> CapabilityGrant {
    CapabilityGrant::new(
        AccessGrant::known([
            SourceOperation::ReadOne,
            SourceOperation::ReadPage,
            SourceOperation::Create,
            SourceOperation::Update,
        ]),
        AccessGrant::known(
            resources
                .iter()
                .flat_map(|resource| resource.fields.iter().map(|field| field.name.clone())),
        ),
    )
}

/// Reject a source request before any remote call.
impl From<SourceCapabilityError> for AppError {
    fn from(error: SourceCapabilityError) -> Self {
        AppError::Validation(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn field(name: &str, value: SourceValueSchema) -> SourceFieldSchema {
        SourceFieldSchema {
            name: name.to_owned(),
            value,
            required: false,
            nullable: true,
            read_only: false,
            constraints: SourceFieldConstraints::default(),
            unit: None,
            description: String::new(),
        }
    }

    fn read_only_resource() -> SourceResourceSchema {
        SourceResourceSchema {
            entity: SourceEntity::new("example.devices").expect("entity"),
            operations: BTreeSet::from([SourceOperation::ReadOne, SourceOperation::ReadPage]),
            unmapped_operations: BTreeSet::new(),
            fields: vec![
                SourceFieldSchema {
                    read_only: true,
                    ..field(
                        "id",
                        SourceValueSchema::Scalar {
                            scalar: ScalarType::Text,
                        },
                    )
                },
                SourceFieldSchema {
                    required: true,
                    nullable: false,
                    ..field(
                        "name",
                        SourceValueSchema::Scalar {
                            scalar: ScalarType::Text,
                        },
                    )
                },
            ],
            event_model: None,
        }
    }

    fn grant(
        operations: impl IntoIterator<Item = SourceOperation>,
        fields: impl IntoIterator<Item = &'static str>,
    ) -> CapabilityGrant {
        CapabilityGrant::new(
            AccessGrant::known(operations),
            AccessGrant::known(fields.into_iter().map(str::to_owned)),
        )
    }

    #[test]
    fn read_only_adapter_allows_local_pull_without_remote_mutation() {
        let resource = read_only_resource();
        let all_operations = [
            SourceOperation::ReadOne,
            SourceOperation::ReadPage,
            SourceOperation::Create,
            SourceOperation::Update,
            SourceOperation::Delete,
        ];
        let capability = resource
            .effective_capability(
                &grant(all_operations, ["id", "name"]),
                &grant(all_operations, ["id", "name"]),
                &grant(all_operations, ["id", "name"]),
            )
            .expect("capability");

        assert_eq!(
            capability.operations(),
            &BTreeSet::from([SourceOperation::ReadOne, SourceOperation::ReadPage])
        );
        resource
            .read_page_request(&capability, ["id", "name"], None)
            .expect("local pull is allowed");
        for operation in [
            SourceOperation::Create,
            SourceOperation::Update,
            SourceOperation::Delete,
        ] {
            assert_eq!(
                capability.ensure_operation(operation),
                Err(SourceCapabilityError::UnsupportedOperation { operation })
            );
        }
    }

    #[test]
    fn capability_intersection_cannot_expand_any_grant() {
        let resource = SourceResourceSchema {
            operations: BTreeSet::from([
                SourceOperation::ReadOne,
                SourceOperation::ReadPage,
                SourceOperation::Create,
            ]),
            fields: vec![
                field(
                    "id",
                    SourceValueSchema::Scalar {
                        scalar: ScalarType::Text,
                    },
                ),
                field(
                    "name",
                    SourceValueSchema::Scalar {
                        scalar: ScalarType::Text,
                    },
                ),
            ],
            ..read_only_resource()
        };
        let credential = grant([SourceOperation::ReadOne, SourceOperation::Create], ["id"]);
        let rules = grant(
            [SourceOperation::ReadOne, SourceOperation::ReadPage],
            ["id", "name"],
        );
        let policy = grant([SourceOperation::ReadOne], ["id", "name"]);
        let capability = resource
            .effective_capability(&credential, &rules, &policy)
            .expect("capability");

        assert_eq!(
            capability.operations(),
            &BTreeSet::from([SourceOperation::ReadOne])
        );
        assert_eq!(capability.fields(), &BTreeSet::from(["id".to_owned()]));
        assert!(
            capability.operations().is_subset(
                credential
                    .operations
                    .allowed()
                    .expect("credential operations")
            )
        );
        assert!(
            capability
                .operations()
                .is_subset(rules.operations.allowed().expect("rule operations"))
        );
        assert!(
            capability
                .operations()
                .is_subset(policy.operations.allowed().expect("policy operations"))
        );
    }

    #[test]
    fn unknown_grant_fails_closed() {
        let resource = read_only_resource();
        let error = resource
            .effective_capability(
                &CapabilityGrant::unknown(),
                &grant([SourceOperation::ReadOne], ["id", "name"]),
                &grant([SourceOperation::ReadOne], ["id", "name"]),
            )
            .expect_err("unknown credential grant");
        assert_eq!(
            error,
            SourceCapabilityError::UnknownGrant {
                layer: CapabilityLayer::Credential
            }
        );
    }

    #[test]
    fn unsupported_and_read_only_fields_are_rejected() {
        let resource = read_only_resource();
        let capability = resource
            .effective_capability(
                &grant(
                    [SourceOperation::ReadOne, SourceOperation::ReadPage],
                    ["id"],
                ),
                &grant(
                    [SourceOperation::ReadOne, SourceOperation::ReadPage],
                    ["id", "name"],
                ),
                &grant(
                    [SourceOperation::ReadOne, SourceOperation::ReadPage],
                    ["id", "name"],
                ),
            )
            .expect("capability");

        assert_eq!(
            capability.ensure_field("name"),
            Err(SourceCapabilityError::UnsupportedField {
                field: "name".to_owned()
            })
        );
        let mut resource_with_update = resource;
        resource_with_update
            .operations
            .insert(SourceOperation::Update);
        let capability = resource_with_update
            .effective_capability(
                &grant(
                    [
                        SourceOperation::ReadOne,
                        SourceOperation::ReadPage,
                        SourceOperation::Update,
                    ],
                    ["id", "name"],
                ),
                &grant(
                    [
                        SourceOperation::ReadOne,
                        SourceOperation::ReadPage,
                        SourceOperation::Update,
                    ],
                    ["id", "name"],
                ),
                &grant(
                    [
                        SourceOperation::ReadOne,
                        SourceOperation::ReadPage,
                        SourceOperation::Update,
                    ],
                    ["id", "name"],
                ),
            )
            .expect("capability");
        assert_eq!(
            capability.ensure_request(SourceOperation::Update, ["id"]),
            Err(SourceCapabilityError::ReadOnlyField {
                field: "id".to_owned()
            })
        );
    }

    #[test]
    fn schema_metadata_round_trips_exactly() {
        let resource = SourceResourceSchema {
            entity: SourceEntity::new("example.devices").expect("entity"),
            operations: BTreeSet::from([SourceOperation::ReadOne]),
            unmapped_operations: BTreeSet::from(["subscribe".to_owned()]),
            fields: vec![
                SourceFieldSchema {
                    name: "weight".to_owned(),
                    value: SourceValueSchema::Choice {
                        choices: vec![
                            SourceChoice {
                                value: json!(1),
                                label: "Light".to_owned(),
                            },
                            SourceChoice {
                                value: json!(true),
                                label: "Enabled".to_owned(),
                            },
                        ],
                        value: Box::new(SourceValueSchema::Scalar {
                            scalar: ScalarType::Integer,
                        }),
                    },
                    required: true,
                    nullable: false,
                    read_only: false,
                    constraints: SourceFieldConstraints {
                        max_length: Some(json!(16)),
                        minimum: Some(json!(0)),
                        maximum: Some(json!(1000)),
                        pattern: Some("[0-9]+".to_owned()),
                        default: Some(json!(1)),
                    },
                    unit: Some("MHz".to_owned()),
                    description: "Declared weight".to_owned(),
                },
                SourceFieldSchema {
                    name: "device".to_owned(),
                    value: SourceValueSchema::Relation {
                        target: SourceEntity::new("example.sites").expect("target"),
                        cardinality: RelationCardinality::Many,
                    },
                    required: false,
                    nullable: true,
                    read_only: true,
                    constraints: SourceFieldConstraints::default(),
                    unit: None,
                    description: String::new(),
                },
            ],
            event_model: None,
        };
        let encoded = serde_json::to_string(&resource).expect("serialize");
        let decoded: SourceResourceSchema = serde_json::from_str(&encoded).expect("deserialize");
        assert_eq!(decoded, resource);
        assert_eq!(
            decoded
                .field("weight")
                .expect("weight")
                .validate_presence(None),
            Err(SourceValueError::MissingRequiredField {
                field: "weight".to_owned()
            })
        );
        assert_eq!(
            decoded
                .field("weight")
                .expect("weight")
                .validate_presence(Some(&Value::Null)),
            Err(SourceValueError::NullNotAllowed {
                field: "weight".to_owned()
            })
        );
        assert!(
            decoded
                .field("device")
                .expect("device")
                .validate_presence(Some(&Value::Null))
                .is_ok()
        );
    }

    #[test]
    fn partial_coverage_does_not_prove_absence() {
        for (coverage, authoritative) in [
            (SourceCoverage::Complete, true),
            (SourceCoverage::Partial, false),
            (SourceCoverage::Unknown, false),
        ] {
            let catalogue = SourceCatalogue {
                resources: Vec::new(),
                coverage,
            };
            assert_eq!(catalogue.absence_is_authoritative(), authoritative);
        }
    }
}
