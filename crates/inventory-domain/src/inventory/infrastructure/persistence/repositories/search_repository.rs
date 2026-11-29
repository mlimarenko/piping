use std::collections::HashMap;

use serde_json::Value;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Row};

use super::native::connection_target_repository::{
    ConnectionTargetFilters, push_connection_projection, push_connection_target_filter_predicates,
};
use super::related_site_fields::push_site_custom_scalar;
use super::search_subjects::{self, SearchSubjectDef, SubjectProjection};
use super::visibility_sql::{VisibilityColumns, push_visibility_expr};
use crate::access_control::domain::VisibilityPredicate;
use crate::custom_fields::domain::{
    ApplicabilitySqlSubject, CustomFieldDefinition, FilterLogic, UiVisible,
    push_applicability_predicate,
};
use crate::errors::AppError;
use crate::inventory::domain::search::{
    InventoryFieldOrigin, InventorySearchAccess, InventorySearchField, InventorySearchFilter,
    InventorySearchResponse, SearchFilterOperator, SearchObjectType, SearchText,
    ValidatedInventorySearch,
};
use crate::shared::list_query::{ListValueType, custom_field_scalar_type};

type Definitions = HashMap<String, Vec<CustomFieldDefinition>>;

#[derive(Debug, Clone)]
pub struct ConnectionTargetSearch {
    pub text: SearchText,
    pub access: InventorySearchAccess,
    pub definitions: Definitions,
}

/// Resolve one of the pre-registry search kinds to its registered subject.
///
/// The six kinds remain the internal vocabulary of field discovery and
/// Connections; their descriptors are the same rows the public registry uses.
fn legacy_subject(kind: SearchObjectType) -> &'static SearchSubjectDef {
    search_subjects::search_subject(kind.token()).expect("legacy inventory kind is registered")
}

fn operators(kind: ListValueType) -> Vec<SearchFilterOperator> {
    use SearchFilterOperator::{Contains, Eq, Gt, Gte, Lt, Lte, Neq};
    match kind {
        ListValueType::Integer
        | ListValueType::Decimal
        | ListValueType::Date
        | ListValueType::Datetime => vec![Eq, Neq, Lt, Lte, Gt, Gte],
        ListValueType::Text => vec![Eq, Neq, Contains],
        ListValueType::Boolean | ListValueType::Object => vec![Eq, Neq],
    }
}

fn descriptor(
    key: String,
    label: Option<String>,
    kind: ListValueType,
    searchable: bool,
    filterable: bool,
) -> InventorySearchField {
    InventorySearchField {
        label_key: if label.is_some() {
            String::new()
        } else {
            match key.as_str() {
                "name" | "status" => key.clone(),
                "target_kind" => "inventoryOrdering.fields.targetKind".to_owned(),
                "device_type" => "inventory.resources.fields.deviceType".to_owned(),
                "asset_tag" => "inventory.resources.fields.assetTag".to_owned(),
                "dns_name" => "inventory.resources.fields.dnsName".to_owned(),
                _ => format!("inventory.resources.fields.{key}"),
            }
        },
        field: key,
        label,
        value_type: kind,
        searchable,
        origin: None,
        filter_operators: if filterable {
            operators(kind)
        } else {
            Vec::new()
        },
    }
}

fn push_meta(
    builder: &mut QueryBuilder<Postgres>,
    field: InventorySearchField,
    meta_only: bool,
) -> Result<(), AppError> {
    builder.push_bind(
        serde_json::to_value(field).map_err(|error| AppError::Internal(error.to_string()))?,
    );
    builder.push(if meta_only {
        "::jsonb AS meta"
    } else {
        "::jsonb AS meta, "
    });
    Ok(())
}

fn push_related_site_visibility(
    builder: &mut QueryBuilder<Postgres>,
    access: &InventorySearchAccess,
) {
    push_visibility_expr(
        builder,
        access
            .inventory
            .get("dcim.site")
            .unwrap_or(&VisibilityPredicate::Never),
        &VisibilityColumns {
            id: "related.id",
            object_type: "'dcim.site'",
            role_id: "NULL::uuid",
            site_id: "NULL::uuid",
            region_id: "NULL::uuid",
            tenant_id: "related.tenant_id",
            platform_id: "NULL::uuid",
            cluster_id: "NULL::uuid",
            status: "related.status",
            inventory_attributes: None,
        },
    );
}

fn push_connection_candidates(
    builder: &mut QueryBuilder<Postgres>,
    filters: &ConnectionTargetFilters,
    meta_only: bool,
) {
    builder.push("ct_candidates AS MATERIALIZED (");
    if meta_only {
        builder.push("SELECT id, target_kind FROM (");
    }
    push_connection_projection(builder, filters);
    push_connection_target_filter_predicates(builder, filters);
    if meta_only {
        builder.push(") filtered_candidates");
    }
    builder.push(")");
}

/// Tests whether any permitted host has a permitted related site, without
/// constructing the search scalar dataset.
pub async fn connection_has_visible_site(
    pool: &PgPool,
    access: &InventorySearchAccess,
    filters: &ConnectionTargetFilters,
) -> Result<bool, AppError> {
    let mut builder = QueryBuilder::<Postgres>::new("WITH ");
    push_connection_candidates(&mut builder, filters, true);
    builder.push(" SELECT EXISTS (");
    for (index, kind) in [SearchObjectType::Device, SearchObjectType::VirtualMachine]
        .into_iter()
        .enumerate()
    {
        if index > 0 {
            builder.push(" UNION ALL ");
        }
        let subject = legacy_subject(kind);
        builder.push("SELECT 1 FROM ").push(subject.table)
            .push(" t JOIN ct_candidates search_target ON search_target.id=t.id AND search_target.target_kind=")
            .push_bind(host_target_kind(subject).to_owned())
            .push(" JOIN dcim_site related ON related.id=t.site_id WHERE ");
        push_visibility_expr(&mut builder, &access.connection_targets, &subject.columns);
        builder.push(" AND ");
        push_visibility_expr(
            &mut builder,
            access
                .inventory
                .get(subject.token)
                .unwrap_or(&VisibilityPredicate::Never),
            &subject.columns,
        );
        builder.push(" AND ");
        push_related_site_visibility(&mut builder, access);
    }
    builder.push(")");
    Ok(builder.build_query_scalar::<bool>().fetch_one(pool).await?)
}

fn push_related_fields(
    builder: &mut QueryBuilder<Postgres>,
    access: &InventorySearchAccess,
    host_visibility: &VisibilityPredicate,
    host_columns: &VisibilityColumns,
    subject: &'static SearchSubjectDef,
    definitions: &Definitions,
    meta_only: bool,
) -> Result<(), AppError> {
    let mut fields = vec![
        (
            "site.name",
            "dcim_site",
            "dcim.site",
            "'dcim.site'",
            "t.site_id",
            "related.name",
            "related.tenant_id",
            "related.status",
        ),
        (
            "region",
            "dcim_region",
            "dcim.region",
            "'dcim.region'",
            "(SELECT region_id FROM dcim_site WHERE id=t.site_id)",
            "related.name",
            "NULL::uuid",
            "NULL::text",
        ),
        (
            "tenant",
            "tenancy_tenant",
            "tenancy.tenant",
            "'tenancy.tenant'",
            "t.tenant_id",
            "related.name",
            "NULL::uuid",
            "NULL::text",
        ),
        (
            "role",
            "dcim_devicerole",
            "dcim.devicerole",
            "'dcim.devicerole'",
            "t.role_id",
            "related.name",
            "NULL::uuid",
            "NULL::text",
        ),
        (
            "platform",
            "dcim_platform",
            "dcim.platform",
            "'dcim.platform'",
            "t.platform_id",
            "related.name",
            "NULL::uuid",
            "NULL::text",
        ),
        (
            "cluster",
            "virtualization_cluster",
            "virtualization.cluster",
            "'virtualization.cluster'",
            "t.cluster_id",
            "related.name",
            "related.tenant_id",
            "NULL::text",
        ),
    ];
    if subject.token == "dcim.device" {
        fields.extend([
            (
                "device_type",
                "dcim_devicetype",
                "dcim.devicetype",
                "'dcim.devicetype'",
                "t.device_type_id",
                "related.model",
                "NULL::uuid",
                "NULL::text",
            ),
            (
                "manufacturer",
                "dcim_manufacturer",
                "dcim.manufacturer",
                "'dcim.manufacturer'",
                "(SELECT manufacturer_id FROM dcim_devicetype WHERE id=t.device_type_id)",
                "related.name",
                "NULL::uuid",
                "NULL::text",
            ),
        ]);
    }
    for (key, table, token, object_type, foreign_key, label, tenant_id, status) in fields {
        builder.push(" UNION ALL SELECT ");
        let mut field = descriptor(key.into(), None, ListValueType::Text, true, true);
        if key == "site.name" {
            field.origin = Some(InventoryFieldOrigin {
                relation: "site".into(),
                object_type: "dcim.site".into(),
                field: "name".into(),
            });
            field.label_key = "inventory.resources.fields.site".into();
        }
        push_meta(builder, field, meta_only)?;
        if !meta_only {
            builder
                .push("NULLIF(to_jsonb(")
                .push(label)
                .push("), '\"\"'::jsonb), 'builtin'::text, NULL::timestamptz");
        }
        builder
            .push(" FROM ")
            .push(table)
            .push(" related WHERE related.id=")
            .push(foreign_key)
            .push(" AND ");
        push_visibility_expr(builder, host_visibility, host_columns);
        builder.push(" AND ");
        if key == "site.name" {
            push_related_site_visibility(builder, access);
        } else {
            push_visibility_expr(
                builder,
                access
                    .inventory
                    .get(token)
                    .unwrap_or(&VisibilityPredicate::Never),
                &VisibilityColumns {
                    id: "related.id",
                    object_type,
                    role_id: "NULL::uuid",
                    site_id: "NULL::uuid",
                    region_id: "NULL::uuid",
                    tenant_id,
                    platform_id: "NULL::uuid",
                    cluster_id: "NULL::uuid",
                    status,
                    inventory_attributes: None,
                },
            );
        }
        if key == "region" {
            builder.push(" AND EXISTS (SELECT 1 FROM dcim_site region_parent WHERE region_parent.id=t.site_id AND ");
            push_visibility_expr(
                builder,
                access
                    .inventory
                    .get("dcim.site")
                    .unwrap_or(&VisibilityPredicate::Never),
                &VisibilityColumns {
                    id: "region_parent.id",
                    object_type: "'dcim.site'",
                    role_id: "NULL::uuid",
                    site_id: "NULL::uuid",
                    region_id: "NULL::uuid",
                    tenant_id: "region_parent.tenant_id",
                    platform_id: "NULL::uuid",
                    cluster_id: "NULL::uuid",
                    status: "region_parent.status",
                    inventory_attributes: None,
                },
            );
            builder.push(")");
        }
    }
    for builtin in legacy_subject(SearchObjectType::Site)
        .builtins
        .iter()
        .filter(|builtin| builtin.key != "name")
    {
        let (key, column, value_type) = (builtin.key, builtin.expression, builtin.value_type);
        let mut field = descriptor(key.into(), None, value_type, true, true);
        field.field = format!("site.{key}");
        field.origin = Some(InventoryFieldOrigin {
            relation: "site".into(),
            object_type: "dcim.site".into(),
            field: key.into(),
        });
        builder.push(" UNION ALL SELECT ");
        push_meta(builder, field, meta_only)?;
        if !meta_only {
            builder
                .push("NULLIF(to_jsonb(")
                .push(column.replace("t.", "related."))
                .push("), '\"\"'::jsonb), 'builtin'::text, NULL::timestamptz");
        }
        builder.push(" FROM dcim_site related WHERE related.id=t.site_id AND ");
        push_visibility_expr(builder, host_visibility, host_columns);
        builder.push(" AND ");
        push_related_site_visibility(builder, access);
    }
    for definition in definitions
        .get("dcim.site")
        .into_iter()
        .flatten()
        .filter(|field| !field.is_secret && field.ui_visible != UiVisible::Hidden)
    {
        let Some(value_type) = custom_field_scalar_type(definition.field_type) else {
            continue;
        };
        let mut field = descriptor(
            format!("site.cf_{}", definition.name),
            Some(if definition.label.is_empty() {
                definition.name.clone()
            } else {
                definition.label.clone()
            }),
            value_type,
            definition.search_weight > 0,
            definition.filter_logic != FilterLogic::Disabled,
        );
        field.origin = Some(InventoryFieldOrigin {
            relation: "site".into(),
            object_type: "dcim.site".into(),
            field: format!("cf_{}", definition.name),
        });
        builder.push(" UNION ALL SELECT ");
        push_meta(builder, field, meta_only)?;
        if !meta_only {
            push_site_custom_scalar(
                builder,
                "related.custom_field_data",
                &definition.name,
                value_type,
                false,
            );
            builder.push(", 'custom_field'::text, NULL::timestamptz");
        }
        builder.push(" FROM dcim_site related WHERE related.id=t.site_id AND ");
        push_visibility_expr(builder, host_visibility, host_columns);
        builder.push(" AND ");
        push_related_site_visibility(builder, access);
        builder.push(" AND ");
        push_applicability_predicate(
            builder,
            definition.id,
            ApplicabilitySqlSubject::Site,
            "related.id",
        );
    }
    Ok(())
}

/// Every consumer starts from this permission-filtered scalar relation. No raw
/// JSON, hidden definition, or denied row enters matching or metadata discovery.
fn dataset(
    access: &InventorySearchAccess,
    subjects: &[&'static SearchSubjectDef],
    definitions: &Definitions,
    connections: Option<&ConnectionTargetFilters>,
    meta_only: bool,
) -> Result<QueryBuilder<Postgres>, AppError> {
    let all;
    let subjects = if subjects.is_empty() {
        all = search_subjects::subjects().collect::<Vec<_>>();
        all.as_slice()
    } else {
        subjects
    };
    let mut builder = QueryBuilder::new("WITH ");
    if subjects.iter().any(|subject| is_host(subject)) {
        if let Some(filters) = connections {
            push_connection_candidates(&mut builder, filters, meta_only);
        } else {
            builder.push("ct_candidates AS MATERIALIZED (");
            // The inventory route supplies its own row and parent visibility.
            builder.push(super::native::connection_target_repository::LIST_SQL);
            builder.push(")");
        }
        builder.push(", ");
    }
    builder.push("fields AS MATERIALIZED (");
    for (index, subject) in subjects.iter().copied().enumerate() {
        if index > 0 {
            builder.push(" UNION ALL ");
        }
        let visibility = access
            .inventory
            .get(subject.token)
            .unwrap_or(&VisibilityPredicate::Never);
        let host = is_host(subject);
        builder.push("SELECT ");
        if !meta_only {
            builder
                .push_bind(subject.token.to_owned())
                .push("::text AS object_type, t.id, ");
            push_subject_label(&mut builder, subject, access);
            builder.push(" AS label, ");
            if host {
                let parent_columns = VisibilityColumns {
                    id: "parent.id",
                    object_type: "'dcim.site'",
                    tenant_id: "parent.tenant_id",
                    status: "parent.status",
                    ..subject.columns
                };
                builder.push("COALESCE((SELECT jsonb_build_array(jsonb_build_object('object_type','dcim.site','object_id',parent.id,'label',parent.name)) FROM dcim_site parent WHERE parent.id=t.site_id AND ");
                push_visibility_expr(
                    &mut builder,
                    access
                        .inventory
                        .get("dcim.site")
                        .unwrap_or(&VisibilityPredicate::Never),
                    &parent_columns,
                );
                if connections.is_some() {
                    builder.push(" AND ");
                    push_visibility_expr(&mut builder, visibility, &subject.columns);
                }
                builder.push("), '[]'::jsonb) AS path, CASE WHEN ");
                push_visibility_expr(&mut builder, &access.connection_targets, &subject.columns);
                builder.push(" THEN t.id END AS connection_target_id, ");
            } else {
                builder.push("'[]'::jsonb AS path, NULL::uuid AS connection_target_id, ");
            }
        }
        if meta_only {
            builder.push("f.meta FROM ");
        } else {
            builder.push("f.meta, f.value, f.source, f.observed_at FROM ");
        }
        builder.push(subject.table).push(" t ");
        if host {
            builder
                .push("JOIN ct_candidates search_target ON search_target.id=t.id AND search_target.target_kind=")
                .push_bind(host_target_kind(subject).to_owned())
                .push(" ");
        }
        builder.push("CROSS JOIN LATERAL (");
        for (field_index, builtin) in subject.builtins.iter().enumerate() {
            if field_index > 0 {
                builder.push(" UNION ALL ");
            }
            builder.push("SELECT ");
            push_meta(
                &mut builder,
                descriptor(
                    builtin.key.into(),
                    builtin.label.map(str::to_owned),
                    builtin.value_type,
                    true,
                    true,
                ),
                meta_only,
            )?;
            if !meta_only {
                builder
                .push("NULLIF(to_jsonb(")
                .push(builtin.expression)
                .push("), '\"\"'::jsonb) AS value, 'builtin'::text AS source, NULL::timestamptz AS observed_at");
            }
            if connections.is_some() && !matches!(builtin.key, "name" | "status") {
                builder.push(" WHERE ");
                push_visibility_expr(&mut builder, visibility, &subject.columns);
            }
        }
        if host {
            for (key, column) in [
                ("address", "search_target.address"),
                ("target_kind", "search_target.target_kind"),
            ] {
                builder.push(" UNION ALL SELECT ");
                push_meta(
                    &mut builder,
                    descriptor(key.into(), None, ListValueType::Text, true, true),
                    meta_only,
                )?;
                if !meta_only {
                    builder
                        .push("NULLIF(to_jsonb(")
                        .push(column)
                        .push("), '\"\"'::jsonb), 'builtin'::text, NULL::timestamptz");
                }
            }
            push_related_fields(
                &mut builder,
                access,
                visibility,
                &subject.columns,
                subject,
                definitions,
                meta_only,
            )?;
        }
        for definition in definitions
            .get(subject.token)
            .into_iter()
            .flatten()
            .filter(|field| !field.is_secret && field.ui_visible != UiVisible::Hidden)
        {
            let Some(value_type) = custom_field_scalar_type(definition.field_type) else {
                continue;
            };
            let field = descriptor(
                format!("cf_{}", definition.name),
                Some(if definition.label.is_empty() {
                    definition.name.clone()
                } else {
                    definition.label.clone()
                }),
                value_type,
                definition.search_weight > 0,
                definition.filter_logic != FilterLogic::Disabled,
            );
            builder.push(" UNION ALL SELECT ");
            push_meta(&mut builder, field, meta_only)?;
            if !meta_only {
                builder.push("CASE WHEN jsonb_typeof(raw.value)=");
                builder.push_bind(
                    match value_type {
                        ListValueType::Integer | ListValueType::Decimal => "number",
                        ListValueType::Boolean => "boolean",
                        _ => "string",
                    }
                    .to_owned(),
                );
                if matches!(value_type, ListValueType::Date | ListValueType::Datetime) {
                    builder
                        .push(" AND pg_input_is_valid(raw.value #>> '{}', ")
                        .push_bind(
                            if value_type == ListValueType::Date {
                                "date"
                            } else {
                                "timestamp with time zone"
                            }
                            .to_owned(),
                        )
                        .push(")");
                }
                builder.push(" THEN NULLIF(raw.value, '\"\"'::jsonb) END AS value, 'custom_field'::text AS source, NULL::timestamptz AS observed_at FROM (SELECT COALESCE(NULLIF(t.custom_field_data -> ")
                .push_bind(definition.name.clone()).push(", 'null'::jsonb), ")
                .push_bind(definition.default_value.clone().unwrap_or(Value::Null)).push("::jsonb) AS value) raw");
            }
            builder.push(" WHERE ");
            push_applicability_predicate(
                &mut builder,
                definition.id,
                subject.applicability,
                "t.id",
            );
            if connections.is_some() {
                builder.push(" AND ");
                push_visibility_expr(&mut builder, visibility, &subject.columns);
            }
        }
        if host {
            builder.push(" UNION ALL SELECT jsonb_build_object('field','metric_' || m.metric_query_id::text,'label_key','','label',COALESCE(m.label,q.name),'value_type',CASE m.value_type WHEN 'number' THEN 'decimal' ELSE m.value_type END,'searchable',true,'filter_operators',CASE m.value_type WHEN 'number' THEN '[\"eq\",\"neq\",\"lt\",\"lte\",\"gt\",\"gte\"]'::jsonb WHEN 'text' THEN '[\"eq\",\"neq\",\"contains\"]'::jsonb ELSE '[\"eq\",\"neq\"]'::jsonb END) AS meta");
            if !meta_only {
                builder.push(", CASE m.value_type WHEN 'text' THEN to_jsonb(m.text_value) WHEN 'number' THEN to_jsonb(m.number_value) ELSE to_jsonb(m.boolean_value) END AS value, 'monitoring'::text AS source, m.observed_at");
            }
            builder.push(" FROM monitoring_latest_scalar m JOIN monitoring_search_generation g ON g.singleton AND g.generation=m.generation JOIN monitoring_metric_query q ON q.id=m.metric_query_id AND q.enabled JOIN monitoring_query_source qs ON qs.id=m.query_source_id AND qs.enabled WHERE ")
                .push(if host_target_kind(subject) == "device" { "m.device_id" } else { "m.virtual_machine_id" })
                .push("=t.id AND m.expires_at > now() AND ");
            push_visibility_expr(&mut builder, &access.connection_targets, &subject.columns);
            if connections.is_some() {
                builder.push(" AND ");
                push_visibility_expr(&mut builder, visibility, &subject.columns);
            }
        }
        builder.push(") f WHERE ");
        push_visibility_expr(
            &mut builder,
            if connections.is_some() {
                &access.connection_targets
            } else {
                visibility
            },
            &subject.columns,
        );
    }
    builder.push(") ");
    Ok(builder)
}

/// Whether the subject projects connection-target rows.
fn is_host(subject: &SearchSubjectDef) -> bool {
    matches!(subject.projection, SubjectProjection::Host { .. })
}

/// Connection-target kind of a host subject, empty for a plain one.
fn host_target_kind(subject: &SearchSubjectDef) -> &'static str {
    match subject.projection {
        SubjectProjection::Host { target_kind } => target_kind,
        SubjectProjection::Plain => "",
    }
}

/// Push the subject's display identity.
///
/// A `ComposedLabel` parent is projected only behind that parent's compiled
/// visibility predicate over alias `p`, with the subject's own label as the
/// fallback, so a hidden parent contributes no text. Plain subjects fall back to
/// their row id when the canonical label expression is null.
fn push_subject_label(
    builder: &mut QueryBuilder<Postgres>,
    subject: &'static SearchSubjectDef,
    access: &InventorySearchAccess,
) {
    let Some(composed) = subject.composed_label() else {
        builder
            .push("COALESCE(")
            .push(subject.label())
            .push(", t.id::text)");
        return;
    };
    builder
        .push("COALESCE((SELECT p.")
        .push(composed.column)
        .push(" FROM ")
        .push(composed.parent_table)
        .push(" p WHERE p.id = t.")
        .push(composed.fk)
        .push(" AND ");
    push_visibility_expr(
        builder,
        access
            .inventory
            .get(composed.parent_token)
            .unwrap_or(&VisibilityPredicate::Never),
        &VisibilityColumns {
            id: "p.id",
            object_type: composed.parent_object_type,
            role_id: "NULL::uuid",
            site_id: "NULL::uuid",
            region_id: "NULL::uuid",
            tenant_id: "NULL::uuid",
            platform_id: "NULL::uuid",
            cluster_id: "NULL::uuid",
            status: "NULL::text",
            inventory_attributes: None,
        },
    );
    builder
        .push("), COALESCE(")
        .push(subject.label())
        .push(", t.id::text))");
}

async fn read_fields(
    connection: &mut PgConnection,
    access: &InventorySearchAccess,
    subjects: &[&'static SearchSubjectDef],
    definitions: &Definitions,
) -> Result<Vec<InventorySearchField>, AppError> {
    let mut query = dataset(access, subjects, definitions, None, false)?;
    query.push("SELECT DISTINCT meta FROM fields ORDER BY meta");
    query
        .build_query_scalar::<Value>()
        .fetch_all(connection)
        .await?
        .into_iter()
        .map(|value| {
            serde_json::from_value(value).map_err(|error| AppError::Internal(error.to_string()))
        })
        .collect()
}

pub async fn fields(
    pool: &PgPool,
    access: &InventorySearchAccess,
    kinds: &[SearchObjectType],
    definitions: &Definitions,
) -> Result<Vec<InventorySearchField>, AppError> {
    let subjects = kinds
        .iter()
        .map(|kind| legacy_subject(*kind))
        .collect::<Vec<_>>();
    let mut connection = pool.acquire().await?;
    read_fields(&mut connection, access, &subjects, definitions).await
}

pub async fn connection_fields(
    pool: &PgPool,
    access: &InventorySearchAccess,
    definitions: &Definitions,
    filters: &ConnectionTargetFilters,
) -> Result<Vec<InventorySearchField>, AppError> {
    let mut query = dataset(
        access,
        &[
            legacy_subject(SearchObjectType::Device),
            legacy_subject(SearchObjectType::VirtualMachine),
        ],
        definitions,
        Some(filters),
        true,
    )?;
    query.push("SELECT DISTINCT meta FROM fields ORDER BY meta");
    query
        .build_query_scalar::<Value>()
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(|value| {
            serde_json::from_value(value).map_err(|error| AppError::Internal(error.to_string()))
        })
        .collect()
}

fn valid_filter(filter: &InventorySearchFilter, fields: &[InventorySearchField]) -> bool {
    fields.iter().any(|field| {
        field.field == filter.field
            && field.filter_operators.contains(&filter.op)
            && match field.value_type {
                ListValueType::Integer => filter.value.as_i64().is_some(),
                ListValueType::Decimal => filter.value.as_f64().is_some_and(f64::is_finite),
                ListValueType::Boolean => filter.value.is_boolean(),
                ListValueType::Date => filter.value.as_str().is_some_and(|value| {
                    chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d").is_ok()
                }),
                ListValueType::Datetime => filter
                    .value
                    .as_str()
                    .is_some_and(|value| chrono::DateTime::parse_from_rfc3339(value).is_ok()),
                ListValueType::Text | ListValueType::Object => filter.value.is_string(),
            }
    })
}

fn push_filter(builder: &mut QueryBuilder<Postgres>, filter: &InventorySearchFilter) {
    builder.push("EXISTS (SELECT 1 FROM fields ff WHERE ff.object_type=o.object_type AND ff.id=o.id AND ff.meta->>'field'=")
        .push_bind(filter.field.clone()).push(" AND ff.value IS NOT NULL AND ff.value <> 'null'::jsonb AND CASE ");
    if filter.op == SearchFilterOperator::Contains {
        builder
            .push("WHEN ff.meta->>'value_type'='text' THEN strpos(lower(ff.value #>> '{}'), lower(")
            .push_bind(filter.value.as_str().unwrap_or_default().to_owned())
            .push(")) > 0 ELSE FALSE END)");
        return;
    }
    let operator = match filter.op {
        SearchFilterOperator::Eq => " = ",
        SearchFilterOperator::Neq => " <> ",
        SearchFilterOperator::Lt => " < ",
        SearchFilterOperator::Lte => " <= ",
        SearchFilterOperator::Gt => " > ",
        SearchFilterOperator::Gte => " >= ",
        SearchFilterOperator::Contains => unreachable!(),
    };
    for (guard, cast) in [
        (
            "ff.meta->>'value_type' IN ('integer','decimal') AND jsonb_typeof(ff.value)='number'",
            "numeric",
        ),
        ("ff.meta->>'value_type'='date'", "date"),
        ("ff.meta->>'value_type'='datetime'", "timestamptz"),
        ("ff.meta->>'value_type'='boolean'", "boolean"),
        ("ff.meta->>'value_type' IN ('text','object')", "text"),
    ] {
        // Input is validated against the same snapshot's capabilities. A shared
        // key on another type still cannot force a cast of the wrong scalar.
        let input_matches = match cast {
            "numeric" => filter.value.is_number(),
            "boolean" => filter.value.is_boolean(),
            _ => filter.value.is_string(),
        };
        if !input_matches {
            continue;
        }
        builder
            .push("WHEN ")
            .push(guard)
            .push(" THEN (ff.value #>> '{}')::")
            .push(cast)
            .push(operator)
            .push_bind(
                filter
                    .value
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| filter.value.to_string()),
            )
            .push("::")
            .push(cast)
            .push(" ");
    }
    builder.push("ELSE FALSE END)");
}

/// Necessity predicate for a non-null rank, evaluated before the rank CASE.
///
/// Every text rank requires the term to occur in the normalized value: whole-field
/// equality and full-token equality both contain it, the prefix branch starts an
/// alphanumeric token with it, and the substring branch tests it directly. Numeric
/// value types rank only through numeric equality, which the second arm keeps.
/// Pairs dropped here would be discarded by `WHERE rank IS NOT NULL` anyway, so the
/// matched rows, their rank, score, tie order and snippets are unchanged.
/// PostgreSQL may reorder WHERE conjuncts, so only the guarded CASE arm may cast.
const MATCH_TERM_PREFILTER: &str = r#" WHERE (strpos(n.normalized,terms.term_text)>0 OR CASE
    WHEN terms.numeric_term AND n.meta->>'value_type' IN ('integer','decimal')
        AND pg_input_is_valid(terms.term_text,'numeric')
        AND pg_input_is_valid(n.value #>> '{}','numeric')
    THEN (n.value #>> '{}')::numeric=terms.term_text::numeric
    ELSE FALSE END)"#;

fn push_ranking(
    query: &mut QueryBuilder<Postgres>,
    text: &SearchText,
    filters: &[InventorySearchFilter],
) {
    query.push(", objects AS (SELECT DISTINCT object_type,id,label,path,connection_target_id FROM fields), eligible AS (SELECT o.* FROM objects o WHERE TRUE");
    for filter in filters {
        query.push(" AND ");
        push_filter(query, filter);
    }
    query.push("), normalized AS (SELECT f.*, lower(regexp_replace(btrim(f.value #>> '{}'), '[[:space:]]+', ' ', 'g')) AS normalized FROM fields f JOIN eligible o USING(object_type,id) WHERE f.value IS NOT NULL AND f.value <> 'null'::jsonb");
    if !text.terms.is_empty() {
        query.push(" AND (f.meta->>'searchable')::boolean");
    }
    query.push("), matches AS (");
    if text.terms.is_empty() {
        query.push("SELECT n.*, 0::bigint AS term, 4 AS rank FROM normalized n WHERE n.meta->>'field' = ANY(")
            .push_bind(filters.iter().map(|filter| filter.field.clone()).collect::<Vec<_>>()).push(")");
    } else {
        query.push(r#"SELECT n.*, term_id AS term, CASE
            WHEN n.meta->>'value_type' IN ('integer','decimal') THEN CASE
                WHEN numeric_term AND pg_input_is_valid(term_text, 'numeric') THEN CASE
                    WHEN (n.value #>> '{}')::numeric =
                        (CASE WHEN pg_input_is_valid(term_text, 'numeric') THEN term_text END)::numeric
                    THEN CASE WHEN "#)
            .push_bind(text.terms.len() == 1)
            .push(r#" THEN 0 ELSE 1 END END
            END
            WHEN normalized=whole_query THEN 0
            WHEN term_text=ANY(regexp_split_to_array(normalized, '[^[:alnum:]]+')) THEN 1
            WHEN n.meta->>'value_type' IN ('text','object') AND EXISTS (
                SELECT 1 FROM unnest(regexp_split_to_array(normalized,'[^[:alnum:]]+')) word
                WHERE starts_with(word,term_text)
            ) THEN 2
            WHEN n.meta->>'value_type' IN ('text','object') AND strpos(normalized,term_text)>0 THEN 3
            END AS rank FROM normalized n CROSS JOIN (SELECT "#)
            .push_bind(text.query.clone()).push("::text AS whole_query) phrase CROSS JOIN unnest(")
            .push_bind(text.terms.iter().map(|term| term.text().to_owned()).collect::<Vec<_>>())
            .push("::text[], ")
            .push_bind(text.terms.iter().map(|term| term.is_number()).collect::<Vec<_>>())
            .push("::boolean[]) WITH ORDINALITY AS terms(term_text,numeric_term,term_id)")
            .push(MATCH_TERM_PREFILTER);
    }
    query.push(r#"), scored_matches AS (SELECT m.*,
        CASE WHEN m.meta->>'field' IN ('description','site.description') THEN 2
             WHEN m.source='custom_field' THEN CASE WHEN cf.field_type='longtext' THEN 2 ELSE 0 END
             WHEN m.meta->>'field' IN ('name','site.name','serial','asset_tag','slug','site.slug','dns_name','device_type','manufacturer','role','region','tenant','platform','cluster') THEN 0
             ELSE 1 END AS semantics,
        CASE WHEN m.source='custom_field' THEN COALESCE(cf.search_weight,0) ELSE 0 END AS weight
        FROM matches m LEFT JOIN custom_field cf ON m.source='custom_field'
          AND cf.name = CASE WHEN m.meta->'origin'->>'relation'='site'
              THEN substring(m.meta->'origin'->>'field' FROM 4)
              ELSE substring(m.meta->>'field' FROM 4) END),
        term_scores AS (SELECT DISTINCT ON (object_type,id,term) object_type,id,term,rank,semantics,weight
          FROM scored_matches WHERE rank IS NOT NULL ORDER BY object_type,id,term,rank,semantics,weight DESC),
        scores AS (SELECT object_type,id,max(rank) AS rank,sum(rank) AS score,
          max(semantics) AS semantics,sum(semantics) AS semantics_score,-sum(weight) AS weight_score
          FROM term_scores GROUP BY object_type,id HAVING count(*)="#)
        .push_bind(i64::try_from(text.terms.len().max(1)).unwrap_or(1))
        .push(r#"), search_hits AS (SELECT p.*,s.rank,s.score,s.semantics,s.semantics_score,s.weight_score,jsonb_build_object(
            'object',jsonb_build_object('object_type',p.object_type,'object_id',p.id,'label',p.label),
            'path',p.path,'connection_target_id',p.connection_target_id,
            'matches',(SELECT COALESCE(jsonb_agg(snippet ORDER BY rank,semantics,weight DESC,field),'[]'::jsonb)
              FROM (SELECT * FROM (
                SELECT DISTINCT ON (meta->>'field') meta->>'field' AS field,rank,semantics,weight,
                  jsonb_build_object('field',meta->>'field','label_key',meta->>'label_key',
                    'label',meta->'label','value',CASE WHEN jsonb_typeof(value)='string'
                      THEN to_jsonb(left(value #>> '{}',160)) ELSE value END,
                    'match_kind',CASE rank WHEN 0 THEN 'whole_field' WHEN 1 THEN 'exact_token'
                      WHEN 2 THEN 'prefix' WHEN 3 THEN 'substring' ELSE 'filter' END,
                    'source',source,'observed_at',observed_at,
                    'related_object',CASE WHEN meta->'origin'->>'relation'='site' THEN p.path->0 ELSE NULL END) AS snippet
                FROM scored_matches m WHERE m.object_type=p.object_type AND m.id=p.id AND rank IS NOT NULL
                ORDER BY meta->>'field',rank,semantics,weight DESC
              ) per_field ORDER BY rank,semantics,weight DESC,field LIMIT 4) snippets)) AS hit
            FROM eligible p JOIN scores s USING(object_type,id)) "#);
}

pub(crate) fn connection_search_dataset(
    search: &ConnectionTargetSearch,
    filters: &ConnectionTargetFilters,
) -> Result<QueryBuilder<Postgres>, AppError> {
    let mut query = dataset(
        &search.access,
        &[
            legacy_subject(SearchObjectType::Device),
            legacy_subject(SearchObjectType::VirtualMachine),
        ],
        &search.definitions,
        Some(filters),
        false,
    )?;
    push_ranking(&mut query, &search.text, &[]);
    Ok(query)
}

/// Resolve requested tokens to registry subjects.
///
/// An empty request means every subject. A token outside the registry is the
/// request's own validation error, never a silent empty result.
fn resolve_subjects(tokens: &[String]) -> Result<Vec<&'static SearchSubjectDef>, AppError> {
    let mut subjects = Vec::with_capacity(tokens.len());
    for token in tokens {
        let subject = search_subjects::search_subject(token)
            .ok_or_else(|| AppError::Validation("Invalid inventory search".into()))?;
        subjects.push(subject);
    }
    Ok(subjects)
}

pub async fn search(
    pool: &PgPool,
    access: &InventorySearchAccess,
    request: &ValidatedInventorySearch,
    definitions: &Definitions,
) -> Result<InventorySearchResponse, AppError> {
    if request.terms.is_empty() && request.filters.is_empty() {
        return Ok(InventorySearchResponse {
            items: Vec::new(),
            total: 0,
            limit: request.limit,
            offset: request.offset,
        });
    }
    let subjects = resolve_subjects(&request.types)?;
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    let capabilities = read_fields(&mut tx, access, &subjects, definitions).await?;
    if !request
        .filters
        .iter()
        .all(|filter| valid_filter(filter, &capabilities))
    {
        return Err(AppError::Validation("Invalid inventory search".into()));
    }
    let mut query = dataset(access, &subjects, definitions, None, false)?;
    push_ranking(
        &mut query,
        &SearchText {
            query: request.query.clone(),
            terms: request.terms.clone(),
        },
        &request.filters,
    );
    query.push(", page AS (SELECT * FROM search_hits ORDER BY rank,score,semantics,semantics_score,weight_score,label COLLATE public.natural_sort ASC NULLS LAST,object_type,id LIMIT ")
        .push_bind(i64::from(request.limit)).push(" OFFSET ").push_bind(i64::from(request.offset))
        .push(") SELECT (SELECT count(*) FROM search_hits) AS total, COALESCE((SELECT jsonb_agg(hit ORDER BY rank,score,semantics,semantics_score,weight_score,label COLLATE public.natural_sort ASC NULLS LAST,object_type,id) FROM page),'[]'::jsonb) AS items");
    let row = query.build().fetch_one(&mut *tx).await?;
    let items: Value = row.try_get("items")?;
    let response = InventorySearchResponse {
        items: serde_json::from_value(items)
            .map_err(|error| AppError::Internal(error.to_string()))?,
        total: row.try_get("total")?,
        limit: request.limit,
        offset: request.offset,
    };
    tx.commit().await?;
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_subjects_accepts_every_registry_token_and_rejects_unknown() {
        let all = search_subjects::subjects()
            .map(|subject| subject.token.to_owned())
            .collect::<Vec<_>>();
        assert_eq!(all.len(), 115, "the registry covers every content type");
        assert_eq!(resolve_subjects(&all).unwrap().len(), all.len());

        let error = resolve_subjects(&["dcim.nonexistent".to_owned()]).unwrap_err();
        assert!(matches!(error, AppError::Validation(_)));
    }
}
