//! Batch resolver: `(content_type_id, object_id)` pairs → materialized
//! [`ObjectRef`] projections, with no N+1.
//!
//! Query budget is bounded by the number of *distinct registered models* on a
//! page (≤ the registry size), never by the number of rows: list handlers
//! collect every pair on the page, call [`SqlxObjectRefResolver::resolve`] once,
//! then map each row against the returned map.
//!
//! ## Closed-world dynamic SQL
//!
//! Per-model queries interpolate the target/parent *table* and the parent *fk*
//! column directly into the SQL string. Those identifiers come ONLY from the
//! static `CONTENT_TYPES` registry (`&'static str`), never from user input,
//! and are reached only after a successful registry lookup — so the
//! interpolation is closed-world and injection-free. All UUIDs stay bound via
//! `= ANY($1::uuid[])`.

use std::collections::HashMap;

use sqlx::{PgPool, Row};
use uuid::Uuid;

use super::visibility_sql::{VisibilityColumns, push_visibility_and};
use crate::access_control::domain::VisibilityPredicate;
use crate::errors::AppError;
use crate::inventory::domain::ObjectRef;
use crate::inventory::domain::content_type::{self, ContentTypeDef};

/// Resolves generic-FK pairs to labelled [`ObjectRef`]s in batch.
#[derive(Clone)]
pub struct SqlxObjectRefResolver {
    pool: PgPool,
}

/// Resolution of a single target row: its label, qualified if the model has a
/// parent join. A missing row produces no entry (the caller maps it to
/// `label: None`).
struct ResolvedLabel {
    label: String,
}

impl SqlxObjectRefResolver {
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Resolve a single `(content_type_id, object_id)` pair. Convenience wrapper
    /// over [`Self::resolve`] for get/create/update handlers.
    pub async fn resolve_one(
        &self,
        content_type_id: Uuid,
        object_id: Uuid,
    ) -> Result<ObjectRef, AppError> {
        let map = self.resolve(&[(content_type_id, object_id)]).await?;
        Ok(map
            .get(&(content_type_id, object_id))
            .cloned()
            .unwrap_or(ObjectRef {
                object_type: String::new(),
                object_id,
                label: None,
            }))
    }

    /// Resolve many pairs at once. Returns a map keyed by the input pair.
    ///
    /// - An unknown `content_type_id` (no `inventory_content_type` row) is
    ///   omitted from step 1 and therefore absent from the result; the caller's
    ///   `.get(...).unwrap_or(...)` falls back to a label-less ref.
    /// - A registered content type whose token is not in [`CONTENT_TYPES`]
    ///   yields an `ObjectRef` carrying the row's token with `label: None`
    ///   (never a 500).
    /// - A registered model whose target row is missing (dangling) yields
    ///   `label: None`.
    pub async fn resolve(
        &self,
        pairs: &[(Uuid, Uuid)],
    ) -> Result<HashMap<(Uuid, Uuid), ObjectRef>, AppError> {
        self.resolve_batch(pairs, None).await
    }

    /// A missing type grant withholds the label, never falls back to an
    /// unrestricted lookup. Callers resolve the subject policy set once.
    pub async fn resolve_visible(
        &self,
        pairs: &[(Uuid, Uuid)],
        visibility: &HashMap<String, VisibilityPredicate>,
    ) -> Result<HashMap<(Uuid, Uuid), ObjectRef>, AppError> {
        self.resolve_batch(pairs, Some(visibility)).await
    }

    async fn resolve_batch(
        &self,
        pairs: &[(Uuid, Uuid)],
        visibility: Option<&HashMap<String, VisibilityPredicate>>,
    ) -> Result<HashMap<(Uuid, Uuid), ObjectRef>, AppError> {
        let mut result: HashMap<(Uuid, Uuid), ObjectRef> = HashMap::new();
        if pairs.is_empty() {
            return Ok(result);
        }

        // Step 1: map every distinct content_type_id → its (app_label, model)
        // token in one query.
        let type_ids: Vec<Uuid> = {
            let mut ids: Vec<Uuid> = pairs.iter().map(|(tid, _)| *tid).collect();
            ids.sort_unstable();
            ids.dedup();
            ids
        };

        let type_rows = sqlx::query(
            "SELECT id, app_label, model FROM inventory_content_type WHERE id = ANY($1::uuid[])",
        )
        .bind(&type_ids)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::Database(format!("Failed to load content types: {e}")))?;

        // type_id → canonical token string.
        let mut type_token: HashMap<Uuid, String> = HashMap::with_capacity(type_rows.len());
        for row in &type_rows {
            let id: Uuid = row
                .try_get("id")
                .map_err(|e| AppError::Database(format!("Failed to read content_type id: {e}")))?;
            let app_label: String = row.try_get("app_label").map_err(|e| {
                AppError::Database(format!("Failed to read content_type app_label: {e}"))
            })?;
            let model: String = row.try_get("model").map_err(|e| {
                AppError::Database(format!("Failed to read content_type model: {e}"))
            })?;
            type_token.insert(id, content_type::token(&app_label, &model));
        }

        // Step 2: group object_ids by registered model (def), so each model is
        // queried at most once. Pairs whose type maps to a known token are
        // resolvable; everything else gets a fallback ref below.
        let mut by_def: HashMap<&'static str, (&'static ContentTypeDef, Vec<Uuid>)> =
            HashMap::new();
        for (type_id, object_id) in pairs {
            let Some(token) = type_token.get(type_id) else {
                // Unknown content_type id: no row at all. Leave absent so the
                // caller's fallback applies.
                continue;
            };
            match content_type::by_token(token) {
                Some(def) => {
                    by_def
                        .entry(def.table)
                        .or_insert_with(|| (def, Vec::new()))
                        .1
                        .push(*object_id);
                }
                None => {
                    // Registered in DB but not in the registry: surface the
                    // token, no label, never 500.
                    result.insert(
                        (*type_id, *object_id),
                        ObjectRef {
                            object_type: token.clone(),
                            object_id: *object_id,
                            label: None,
                        },
                    );
                }
            }
        }

        // Step 3: one query per distinct model; build labels.
        // model table → (object_id → label) for rows that exist.
        let mut labels_by_table: HashMap<&'static str, HashMap<Uuid, ResolvedLabel>> =
            HashMap::new();
        for (table, (def, mut object_ids)) in by_def {
            object_ids.sort_unstable();
            object_ids.dedup();
            let predicate = visibility.map(|by_type| by_type.get(&def.token()));
            let labels = match predicate {
                Some(None) => HashMap::new(),
                Some(Some(predicate)) if predicate.is_never() => HashMap::new(),
                _ => {
                    let hidden_parent = VisibilityPredicate::Never;
                    let parent_visibility = visibility.and_then(|by_type| {
                        def.parent.map(|parent| {
                            content_type::CONTENT_TYPES
                                .iter()
                                .find(|definition| definition.table == parent.table)
                                .and_then(|definition| by_type.get(&definition.token()))
                                .unwrap_or(&hidden_parent)
                        })
                    });
                    self.fetch_labels(def, &object_ids, predicate.flatten(), parent_visibility)
                        .await?
                }
            };
            labels_by_table.insert(table, labels);
        }

        // Step 4: assemble the result for every resolvable pair.
        for (type_id, object_id) in pairs {
            let key = (*type_id, *object_id);
            if result.contains_key(&key) {
                continue; // already handled (registered-but-unregistered token).
            }
            let Some(token) = type_token.get(type_id) else {
                continue; // unknown content_type id → caller fallback.
            };
            let Some(def) = content_type::by_token(token) else {
                continue; // handled above.
            };
            let label = labels_by_table
                .get(def.table)
                .and_then(|m| m.get(object_id))
                .map(|resolved| resolved.label.clone());
            result.insert(
                key,
                ObjectRef {
                    object_type: token.clone(),
                    object_id: *object_id,
                    label,
                },
            );
        }

        Ok(result)
    }

    /// Run ONE query for a single model, returning the labels of the rows that
    /// exist. The table/parent identifiers come only from the static registry
    /// `def` (never user input).
    async fn fetch_labels(
        &self,
        def: &ContentTypeDef,
        object_ids: &[Uuid],
        visibility: Option<&VisibilityPredicate>,
        parent_visibility: Option<&VisibilityPredicate>,
    ) -> Result<HashMap<Uuid, ResolvedLabel>, AppError> {
        if object_ids.is_empty() {
            return Ok(HashMap::new());
        }

        let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new("SELECT t.id, ");
        query.push(def.label_expression()).push(" AS name");
        if def.parent.is_some() {
            query.push(", p.name AS parent_name");
        }
        query.push(" FROM ").push(def.table).push(" t ");
        if let Some(parent) = def.parent {
            // A hidden parent withholds the qualifier, not the readable target.
            query
                .push("LEFT JOIN (SELECT t.id,t.name FROM ")
                .push(parent.table)
                .push(" t");
            if let Some(parent_visibility) = parent_visibility {
                if let Some(parent_definition) = content_type::CONTENT_TYPES
                    .iter()
                    .find(|definition| definition.table == parent.table)
                {
                    query.push(" WHERE TRUE");
                    push_visibility_and(
                        &mut query,
                        parent_visibility,
                        &object_ref_visibility_columns(parent_definition),
                    );
                } else {
                    query.push(" WHERE FALSE");
                }
            }
            query.push(") p ON t.").push(parent.fk).push(" = p.id ");
        }
        query
            .push("WHERE t.id = ANY(")
            .push_bind(object_ids)
            .push("::uuid[])");
        if let Some(visibility) = visibility {
            push_visibility_and(&mut query, visibility, &object_ref_visibility_columns(def));
        }
        let rows = query.build().fetch_all(&self.pool).await.map_err(|e| {
            AppError::Database(format!("Failed to resolve labels for {}: {e}", def.table))
        })?;

        let mut labels = HashMap::with_capacity(rows.len());
        for row in &rows {
            let id: Uuid = row
                .try_get("id")
                .map_err(|e| AppError::Database(format!("Failed to read {} id: {e}", def.table)))?;
            let name: String = row.try_get("name").map_err(|e| {
                AppError::Database(format!("Failed to read {} name: {e}", def.table))
            })?;
            let label = if def.parent.is_some() {
                let parent_name: Option<String> = row.try_get("parent_name").ok().flatten();
                match parent_name {
                    Some(parent) => format!("{name} @ {parent}"),
                    None => name,
                }
            } else {
                name
            };
            labels.insert(id, ResolvedLabel { label });
        }
        Ok(labels)
    }
}

/// Region facet of a host row: the direct region of its site, in the same shape
/// the native `dcim_device` / `virtualization_virtualmachine` read models use.
const HOST_REGION_COLUMN: &str =
    "(SELECT region_site.region_id FROM dcim_site region_site WHERE region_site.id = t.site_id)";

/// Column names are closed-world registry attributes, not request input.
///
/// The one SQL facet/attribute projection of a registered inventory row under
/// the `t` alias. Audit target visibility renders a compiled predicate against
/// it instead of inventing a second column map.
pub fn object_ref_visibility_columns(def: &ContentTypeDef) -> VisibilityColumns {
    let keys = content_type::inventory_type_attribute_keys(&def.token()).unwrap_or_default();
    let column = |key, expression| {
        if keys.contains(&key) {
            expression
        } else {
            "NULL::text"
        }
    };
    // A host row is ALSO a connection target, and this projection renders the
    // combined Inventory + CT predicate for it (object-reference labels, audit
    // target rules, the VM child count). A host's declared Inventory keys are
    // site/role/tenant/status only, so gating every column on them would null the
    // host-only facets: a CT constraint naming the row's actual region, platform
    // or cluster could then never match (an allow over-restricts) while its
    // negation matched every row (a deny over-discloses). Both host tables carry
    // the physical columns; region is derived from the site exactly as the native
    // Device/VM read models derive it. This does not widen the typed Inventory
    // leg: those keys stay out of the host's declared facet set, so an Inventory
    // constraint on them is still compiled as an unsupported JSON attribute.
    let host = matches!(
        def.token().as_str(),
        "dcim.device" | "virtualization.virtualmachine"
    );
    let host_column = |expression: &'static str| if host { expression } else { "NULL::text" };
    VisibilityColumns {
        inventory_attributes: if def.token() == "extras.tag" {
            Some(super::extras::tag_repository::TAG_POLICY_ATTRIBUTES)
        } else if keys
            .iter()
            .any(|key| crate::access_control::domain::Facet::from_attribute_key(key).is_none())
        {
            Some(super::dcim::component_template_repository::COMPONENT_TEMPLATE_POLICY_ATTRIBUTES)
        } else {
            None
        },
        id: "t.id",
        object_type: "NULL::text",
        role_id: column("role_id", "t.role_id"),
        site_id: column("site_id", "t.site_id"),
        region_id: if host {
            HOST_REGION_COLUMN
        } else {
            column("region_id", "t.region_id")
        },
        tenant_id: column("tenant_id", "t.tenant_id"),
        platform_id: host_column("t.platform_id"),
        cluster_id: host_column("t.cluster_id"),
        status: column("status", "t.status"),
    }
}
