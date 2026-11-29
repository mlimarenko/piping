use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::field_type::CustomFieldType;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CustomFieldApplicability {
    #[serde(default)]
    pub site_type_ids: Vec<Uuid>,
    #[serde(default)]
    pub device_role_ids: Vec<Uuid>,
    #[serde(default)]
    pub device_type_ids: Vec<Uuid>,
}

#[derive(Debug, Clone, Default, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CustomFieldApplicabilityPatch {
    pub site_type_ids: Option<Vec<Uuid>>,
    pub device_role_ids: Option<Vec<Uuid>>,
    pub device_type_ids: Option<Vec<Uuid>>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ApplicabilityContext {
    pub site_type_id: Option<Uuid>,
    pub device_role_id: Option<Uuid>,
    pub device_type_id: Option<Uuid>,
}

#[derive(Debug, Clone, Copy, Default)]
pub enum ApplicabilitySqlSubject {
    Site,
    Device,
    VirtualMachine,
    ConnectionTarget,
    #[default]
    Other,
}

pub fn push_applicability_predicate(
    builder: &mut sqlx::QueryBuilder<sqlx::Postgres>,
    field_id: Uuid,
    subject: ApplicabilitySqlSubject,
    id_column: &'static str,
) {
    // Unqualified repository ids must be qualified before entering a correlated subquery.
    let id_column = match (subject, id_column) {
        (ApplicabilitySqlSubject::Site, "id") => "dcim_site.id",
        (ApplicabilitySqlSubject::Device, "id") => "dcim_device.id",
        (ApplicabilitySqlSubject::VirtualMachine, "id") => "virtualization_virtualmachine.id",
        (_, column) => column,
    };
    let (site, role, device_type) = match subject {
        ApplicabilitySqlSubject::Site => (
            format!(
                "(SELECT cf_subject.site_type_id FROM dcim_site cf_subject WHERE cf_subject.id={id_column})"
            ),
            "NULL::uuid".to_owned(),
            "NULL::uuid".to_owned(),
        ),
        ApplicabilitySqlSubject::Device => (
            format!(
                "(SELECT cf_site.site_type_id FROM dcim_device cf_subject JOIN dcim_site cf_site ON cf_site.id=cf_subject.site_id WHERE cf_subject.id={id_column})"
            ),
            format!(
                "(SELECT cf_subject.role_id FROM dcim_device cf_subject WHERE cf_subject.id={id_column})"
            ),
            format!(
                "(SELECT cf_subject.device_type_id FROM dcim_device cf_subject WHERE cf_subject.id={id_column})"
            ),
        ),
        ApplicabilitySqlSubject::VirtualMachine => (
            format!(
                "(SELECT cf_site.site_type_id FROM virtualization_virtualmachine cf_subject JOIN dcim_site cf_site ON cf_site.id=cf_subject.site_id WHERE cf_subject.id={id_column})"
            ),
            format!(
                "(SELECT cf_subject.role_id FROM virtualization_virtualmachine cf_subject WHERE cf_subject.id={id_column})"
            ),
            "NULL::uuid".to_owned(),
        ),
        ApplicabilitySqlSubject::ConnectionTarget => (
            "(SELECT cf_site.site_type_id FROM dcim_site cf_site WHERE cf_site.id=connection_targets.site_id)".to_owned(),
            "connection_targets.role_id".to_owned(),
            "connection_targets.device_type_id".to_owned(),
        ),
        ApplicabilitySqlSubject::Other => (
            "NULL::uuid".to_owned(),
            "NULL::uuid".to_owned(),
            "NULL::uuid".to_owned(),
        ),
    };
    builder.push("(");
    push_selector_predicates(
        builder,
        SelectorDefinition::Id(field_id),
        [site, role, device_type].map(SelectorValue::Expression),
    );
    if matches!(subject, ApplicabilitySqlSubject::ConnectionTarget) {
        builder.push(" AND EXISTS (SELECT 1 FROM custom_field_object_type cf_holder JOIN inventory_content_type cf_type ON cf_type.id=cf_holder.content_type_id WHERE cf_holder.custom_field_id=")
            .push_bind(field_id)
            .push(" AND ((connection_targets.target_kind='device' AND cf_type.app_label='dcim' AND cf_type.model='device') OR (connection_targets.target_kind='virtual_machine' AND cf_type.app_label='virtualization' AND cf_type.model='virtualmachine')))");
    }
    builder.push(")");
}

pub fn push_applicability_context_predicate(
    builder: &mut sqlx::QueryBuilder<sqlx::Postgres>,
    definition_id_column: &'static str,
    context: ApplicabilityContext,
) {
    push_selector_predicates(
        builder,
        SelectorDefinition::Column(definition_id_column),
        [
            context.site_type_id,
            context.device_role_id,
            context.device_type_id,
        ]
        .map(SelectorValue::Id),
    );
}

enum SelectorDefinition {
    Id(Uuid),
    Column(&'static str),
}
enum SelectorValue {
    Id(Option<Uuid>),
    Expression(String),
}

fn push_selector_definition(
    builder: &mut sqlx::QueryBuilder<sqlx::Postgres>,
    field: &SelectorDefinition,
) {
    match field {
        SelectorDefinition::Id(id) => {
            builder.push_bind(*id);
        }
        SelectorDefinition::Column(column) => {
            builder.push(*column);
        }
    }
}

fn push_selector_predicates(
    builder: &mut sqlx::QueryBuilder<sqlx::Postgres>,
    field: SelectorDefinition,
    values: [SelectorValue; 3],
) {
    builder.push("(");
    for (index, ((table, column), value)) in [
        ("custom_field_site_type_selector", "site_type_id"),
        ("custom_field_device_role_selector", "device_role_id"),
        ("custom_field_device_type_selector", "device_type_id"),
    ]
    .into_iter()
    .zip(values)
    .enumerate()
    {
        if index > 0 {
            builder.push(" AND ");
        }
        builder
            .push("(NOT EXISTS (SELECT 1 FROM ")
            .push(table)
            .push(" WHERE custom_field_id = ");
        push_selector_definition(builder, &field);
        builder
            .push(") OR EXISTS (SELECT 1 FROM ")
            .push(table)
            .push(" WHERE custom_field_id = ");
        push_selector_definition(builder, &field);
        builder.push(" AND ").push(column).push(" = ");
        match value {
            SelectorValue::Id(id) => {
                builder.push_bind(id);
            }
            SelectorValue::Expression(expression) => {
                builder.push(expression);
            }
        }
        builder.push("))");
    }
    builder.push(")");
}

impl CustomFieldApplicability {
    pub fn matches(&self, context: ApplicabilityContext) -> bool {
        fn matches_one(values: &[Uuid], value: Option<Uuid>) -> bool {
            values.is_empty() || value.is_some_and(|id| values.contains(&id))
        }
        matches_one(&self.site_type_ids, context.site_type_id)
            && matches_one(&self.device_role_ids, context.device_role_id)
            && matches_one(&self.device_type_ids, context.device_type_id)
    }

    pub fn apply_patch(&mut self, patch: &CustomFieldApplicabilityPatch) {
        if let Some(values) = &patch.site_type_ids {
            self.site_type_ids.clone_from(values);
        }
        if let Some(values) = &patch.device_role_ids {
            self.device_role_ids.clone_from(values);
        }
        if let Some(values) = &patch.device_type_ids {
            self.device_type_ids.clone_from(values);
        }
    }
}

/// When a field is shown in the UI. Mirrors `custom_field.ui_visible` and the
/// `custom_field_ui_visible_valid` CHECK (`always` / `if-set` / `hidden`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UiVisible {
    Always,
    IfSet,
    Hidden,
}

impl UiVisible {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Always => "always",
            Self::IfSet => "if-set",
            Self::Hidden => "hidden",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "always" => Some(Self::Always),
            "if-set" => Some(Self::IfSet),
            "hidden" => Some(Self::Hidden),
            _ => None,
        }
    }
}

/// Whether a field is editable in the UI. Mirrors `custom_field.ui_editable`
/// and the `custom_field_ui_editable_valid` CHECK (`yes` / `no` / `hidden`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UiEditable {
    Yes,
    No,
    Hidden,
}

impl UiEditable {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Yes => "yes",
            Self::No => "no",
            Self::Hidden => "hidden",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "yes" => Some(Self::Yes),
            "no" => Some(Self::No),
            "hidden" => Some(Self::Hidden),
            _ => None,
        }
    }
}

/// How a field participates in list filtering. Mirrors
/// `custom_field.filter_logic` and the `custom_field_filter_logic_valid` CHECK
/// (`disabled` / `loose` / `exact`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FilterLogic {
    Disabled,
    Loose,
    Exact,
}

impl FilterLogic {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Loose => "loose",
            Self::Exact => "exact",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "disabled" => Some(Self::Disabled),
            "loose" => Some(Self::Loose),
            "exact" => Some(Self::Exact),
            _ => None,
        }
    }
}

/// A custom-field definition. Maps the `custom_field` row plus its
/// `custom_field_object_type` M2M scope (`object_types`).
///
/// Numeric validators are stored in a `numeric(16,4)` column; the codebase reads
/// such columns as `f64`, so the validators are `Option<f64>` here (no extra
/// decimal dependency).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CustomFieldDefinition {
    pub id: Uuid,
    pub name: String,
    pub label: String,
    pub field_type: CustomFieldType,
    pub description: String,
    pub group_name: String,
    pub required: bool,
    pub enforce_unique: bool,
    pub is_secret: bool,
    pub default_value: Option<Value>,
    pub weight: i32,
    pub validation_minimum: Option<f64>,
    pub validation_maximum: Option<f64>,
    pub validation_regex: String,
    pub validation_schema: Option<Value>,
    pub choice_set_id: Option<Uuid>,
    pub related_object_type_id: Option<Uuid>,
    pub related_object_filter: Option<Value>,
    pub ui_visible: UiVisible,
    pub ui_editable: UiEditable,
    pub is_cloneable: bool,
    pub search_weight: i32,
    pub filter_logic: FilterLogic,
    /// Inventory `content_type` ids this field is scoped to.
    pub object_types: Vec<Uuid>,
    #[serde(default)]
    pub applicability: CustomFieldApplicability,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Fields a caller may set when creating a definition.
#[derive(Debug, Clone)]
pub struct NewCustomFieldDefinition {
    pub name: String,
    pub label: String,
    pub field_type: CustomFieldType,
    pub description: String,
    pub group_name: String,
    pub required: bool,
    pub enforce_unique: bool,
    pub is_secret: bool,
    pub default_value: Option<Value>,
    pub weight: i32,
    pub validation_minimum: Option<f64>,
    pub validation_maximum: Option<f64>,
    pub validation_regex: String,
    pub validation_schema: Option<Value>,
    pub choice_set_id: Option<Uuid>,
    pub related_object_type_id: Option<Uuid>,
    pub related_object_filter: Option<Value>,
    pub ui_visible: UiVisible,
    pub ui_editable: UiEditable,
    pub is_cloneable: bool,
    pub search_weight: i32,
    pub filter_logic: FilterLogic,
    pub object_types: Vec<Uuid>,
    pub applicability: CustomFieldApplicability,
}

/// Fields a caller may patch on an existing definition. `None` leaves a column
/// untouched; `object_types` replaces the scope set when present.
#[derive(Debug, Clone, Default)]
pub struct UpdateCustomFieldDefinition {
    pub label: Option<String>,
    pub field_type: Option<CustomFieldType>,
    pub description: Option<String>,
    pub group_name: Option<String>,
    pub required: Option<bool>,
    pub enforce_unique: Option<bool>,
    pub is_secret: Option<bool>,
    pub default_value: Option<Option<Value>>,
    pub weight: Option<i32>,
    pub validation_minimum: Option<Option<f64>>,
    pub validation_maximum: Option<Option<f64>>,
    pub validation_regex: Option<String>,
    pub validation_schema: Option<Option<Value>>,
    pub choice_set_id: Option<Option<Uuid>>,
    pub related_object_type_id: Option<Option<Uuid>>,
    pub related_object_filter: Option<Option<Value>>,
    pub ui_visible: Option<UiVisible>,
    pub ui_editable: Option<UiEditable>,
    pub is_cloneable: Option<bool>,
    pub search_weight: Option<i32>,
    pub filter_logic: Option<FilterLogic>,
    pub object_types: Option<Vec<Uuid>>,
    pub applicability: Option<CustomFieldApplicabilityPatch>,
}

#[cfg(test)]
mod applicability_tests {
    use super::*;

    #[test]
    fn selector_kinds_are_anded_and_values_are_ored() {
        let site1 = Uuid::now_v7();
        let site2 = Uuid::now_v7();
        let role = Uuid::now_v7();
        let scope = CustomFieldApplicability {
            site_type_ids: vec![site1, site2],
            device_role_ids: vec![role],
            device_type_ids: vec![],
        };
        assert!(scope.matches(ApplicabilityContext {
            site_type_id: Some(site2),
            device_role_id: Some(role),
            device_type_id: None
        }));
        assert!(!scope.matches(ApplicabilityContext {
            site_type_id: Some(site1),
            device_role_id: None,
            device_type_id: None
        }));
        assert!(!scope.matches(ApplicabilityContext {
            site_type_id: None,
            device_role_id: Some(role),
            device_type_id: None
        }));
    }

    #[test]
    fn partial_patch_clears_only_explicit_kind() {
        let mut scope = CustomFieldApplicability {
            site_type_ids: vec![Uuid::now_v7()],
            device_role_ids: vec![Uuid::now_v7()],
            device_type_ids: vec![],
        };
        let patch: CustomFieldApplicabilityPatch =
            serde_json::from_str(r#"{"site_type_ids":[]}"#).expect("patch");
        scope.apply_patch(&patch);
        assert!(scope.site_type_ids.is_empty());
        assert_eq!(scope.device_role_ids.len(), 1);
    }
}
