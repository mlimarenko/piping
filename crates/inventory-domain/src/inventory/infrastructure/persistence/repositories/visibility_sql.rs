//! SQL rendering of a connection-target [`VisibilityPredicate`].
//!
//! Walks the pure predicate AST compiled in the access-control domain and emits
//! a parenthesized boolean SQL expression over a read-model's facet columns, so
//! the database filters rows exactly as the policy engine would decide. Every
//! value is bound (never interpolated).
//!
//! Three-valued-logic faithfulness (the one way SQL can diverge from the pure
//! `matches`): negation is pushed to the leaves (De Morgan) and a negated
//! equality is emitted as `col IS DISTINCT FROM $`, never `NOT (col = $)`. A
//! positive equality uses `IS NOT DISTINCT FROM`, so it too is two-valued for
//! NULL columns. The row id column
//! is never NULL, so id-pattern negation uses ordinary `<>` / `NOT LIKE` / `!~`.
//!
//! `ObjectTypeEq` renders against [`VisibilityColumns::object_type`]: a literal
//! for a single-type read-model, a closed `CASE` over the row's kind for a mixed
//! UNION/CTE, or `NULL::text` where the predicate never tests it. A NULL type
//! therefore matches no `object_type` constraint and, under negation, stays
//! visible exactly as the two-valued reference says.
//!
//! `InventoryAttributeEq` renders against
//! [`VisibilityColumns::inventory_attributes`] as a presence test plus exact
//! `jsonb` equality (`?` and `->` with the key bound, `IS [NOT] DISTINCT FROM`
//! with the value bound). The projection must object-store the same JSON value
//! the enforcement site passes to the engine; no caller string becomes an SQL
//! identifier.

use serde_json::Value;
use sqlx::{Postgres, QueryBuilder};

use crate::access_control::domain::{Facet, VisibilityPredicate};

/// The read-model's SQL column expressions for each facet + the row id. Lets one
/// predicate render against any table alias (`connection_targets.`, `d.`, `v.`,
/// `h.` …). `status` is compared as text; id columns are cast to text so a
/// string-form policy value binds uniformly and matches the canonical lowercase
/// UUID rendering.
#[derive(Debug, Clone, Copy)]
pub struct VisibilityColumns {
    pub id: &'static str,
    /// The row's canonical inventory content type, as a SQL text expression
    /// (a literal for a single-type read-model, a closed `CASE` for a mixed
    /// UNION/CTE, or `NULL::text` where the predicate never tests it). Comparing
    /// it to a policy value uses the same NULL-faithful equality as every facet.
    pub object_type: &'static str,
    pub role_id: &'static str,
    pub site_id: &'static str,
    /// Not a physical row column: a scalar subquery resolving the row's site's
    /// direct region, e.g. `(SELECT s.region_id FROM dcim_site s WHERE s.id =
    /// d.site_id)`. NULL when the row has no site or the site has no region —
    /// the same 3-valued handling as every other facet column.
    pub region_id: &'static str,
    pub tenant_id: &'static str,
    pub platform_id: &'static str,
    pub cluster_id: &'static str,
    pub status: &'static str,
    /// The row's JSON attribute object, for an Inventory typed projection that
    /// declares JSON attributes (component templates: `to_jsonb(t)`; tags: the
    /// ordered `object_types` scope). `None` means the projection supplies no
    /// JSON attributes; an `InventoryAttributeEq` leaf then renders `FALSE`
    /// (deny) instead of a NULL-faithful test that could widen a deny.
    pub inventory_attributes: Option<&'static str>,
}

impl VisibilityColumns {
    fn column(&self, facet: Facet) -> &'static str {
        match facet {
            Facet::RoleId => self.role_id,
            Facet::SiteId => self.site_id,
            Facet::RegionId => self.region_id,
            Facet::TenantId => self.tenant_id,
            Facet::PlatformId => self.platform_id,
            Facet::ClusterId => self.cluster_id,
            Facet::Status => self.status,
        }
    }
}

/// Append `" AND (<predicate>)"` to a filter builder. `Always` appends nothing
/// (all rows already pass); `Never` appends `" AND (FALSE)"`. Call only after a
/// `WHERE` clause already exists (e.g. the connections read-model opens with
/// `WHERE …`).
pub fn push_visibility_and(
    builder: &mut QueryBuilder<Postgres>,
    predicate: &VisibilityPredicate,
    columns: &VisibilityColumns,
) {
    if predicate.is_always() {
        return;
    }
    builder.push(" AND ");
    push_visibility_expr(builder, predicate, columns);
}

/// Push the predicate as a parenthesized boolean expression `(<predicate>)` with
/// no leading connector — for read-models that manage their own `AND`/`WHERE`
/// via a predicate-joining closure (devices/VMs `list_hydrated`). `Always` still
/// emits `(TRUE)` here (unlike [`push_visibility_and`]); callers that can skip it
/// should check [`VisibilityPredicate::is_always`] first.
pub fn push_visibility_expr(
    builder: &mut QueryBuilder<Postgres>,
    predicate: &VisibilityPredicate,
    columns: &VisibilityColumns,
) {
    builder.push("(");
    render(builder, predicate, columns, false);
    builder.push(")");
}

/// Render `predicate` (optionally negated, De Morgan pushed to leaves) into the
/// builder as a boolean SQL expression.
fn render(
    builder: &mut QueryBuilder<Postgres>,
    predicate: &VisibilityPredicate,
    columns: &VisibilityColumns,
    negated: bool,
) {
    match predicate {
        VisibilityPredicate::Always => render_bool_const(builder, true, negated),
        VisibilityPredicate::Never => render_bool_const(builder, false, negated),
        VisibilityPredicate::Eq { facet, value } => {
            render_eq(builder, columns.column(*facet), value, negated);
        }
        VisibilityPredicate::ObjectTypeEq { value } => {
            render_eq(builder, columns.object_type, value, negated);
        }
        VisibilityPredicate::InventoryAttributeEq { key, value } => {
            match columns.inventory_attributes {
                Some(attributes) => {
                    render_inventory_attribute_eq(builder, attributes, key, value, negated);
                }
                // Compile only produces this leaf together with a declared row
                // projection; reaching here without one is a caller contract
                // violation. Render an unconditionally false test so neither an
                // allow leg nor a negated deny leg can admit a row on a guess.
                None => {
                    builder.push("FALSE");
                }
            }
        }
        VisibilityPredicate::IsNull { facet } => {
            builder.push(columns.column(*facet));
            builder.push(if negated { " IS NOT NULL" } else { " IS NULL" });
        }
        VisibilityPredicate::IdMatch { pattern } => {
            render_id_match(
                builder,
                columns.id,
                pattern,
                negated,
                pattern.contains(':').then_some("connection_target:"),
            );
        }
        VisibilityPredicate::InventoryIdMatch { pattern } => {
            render_id_match(
                builder,
                columns.id,
                pattern,
                negated,
                pattern.contains(':').then_some("inventory:"),
            );
        }
        VisibilityPredicate::InventoryIdEq { value } => {
            push_id_column(builder, columns.id, Some("inventory:"));
            builder.push(if negated {
                " IS DISTINCT FROM "
            } else {
                " IS NOT DISTINCT FROM "
            });
            builder.push_bind(value.clone());
        }
        VisibilityPredicate::And(items) => {
            // De Morgan: NOT(a AND b) = (NOT a) OR (NOT b).
            render_join(
                builder,
                items,
                columns,
                negated,
                if negated { " OR " } else { " AND " },
            );
        }
        VisibilityPredicate::Or(items) => {
            render_join(
                builder,
                items,
                columns,
                negated,
                if negated { " AND " } else { " OR " },
            );
        }
        VisibilityPredicate::Not(inner) => {
            render(builder, inner, columns, !negated);
        }
    }
}

/// Push a boolean literal, flipping under negation. `base` is the un-negated
/// truth value (`Always` → `true`, `Never` → `false`).
fn render_bool_const(builder: &mut QueryBuilder<Postgres>, base: bool, negated: bool) {
    builder.push(if base ^ negated { "TRUE" } else { "FALSE" });
}

/// Render a facet equality leaf. Compare as text so a string-form policy value
/// binds uniformly against uuid or text columns; a negated equality uses `IS
/// DISTINCT FROM` for three-valued-logic faithfulness on NULL columns.
fn render_eq(
    builder: &mut QueryBuilder<Postgres>,
    column: &'static str,
    value: &str,
    negated: bool,
) {
    builder.push(column);
    builder.push("::text ");
    builder.push(if negated {
        "IS DISTINCT FROM "
    } else {
        "IS NOT DISTINCT FROM "
    });
    builder.push_bind(value.to_string());
}

/// Render one exact JSON attribute equality. Presence and value are separate
/// tests: `jsonb -> key` is SQL NULL for an absent key, so `IS DISTINCT FROM`
/// keeps an absent key distinct from a key present with JSON null, and array
/// comparison stays order-sensitive. Both the key and the value are bound; no
/// caller string becomes an identifier.
fn render_inventory_attribute_eq(
    builder: &mut QueryBuilder<Postgres>,
    attributes: &'static str,
    key: &str,
    value: &Value,
    negated: bool,
) {
    builder.push("((");
    builder.push(attributes);
    builder.push(" ? ");
    builder.push_bind(key.to_string());
    builder.push(") ");
    builder.push(if negated { "IS NOT TRUE OR " } else { "AND " });
    builder.push("(");
    builder.push(attributes);
    builder.push(" -> ");
    builder.push_bind(key.to_string());
    builder.push(") ");
    builder.push(if negated {
        "IS DISTINCT FROM "
    } else {
        "IS NOT DISTINCT FROM "
    });
    builder.push_bind(value.clone());
    builder.push("::jsonb)");
}

fn render_join(
    builder: &mut QueryBuilder<Postgres>,
    items: &[VisibilityPredicate],
    columns: &VisibilityColumns,
    negated: bool,
    separator: &str,
) {
    // Empty AND = TRUE, empty OR = FALSE (mirrors `matches` all()/any()); under
    // negation those constants flip.
    if items.is_empty() {
        // The separator already reflects De Morgan's law when negated.
        let is_and_join = separator.contains("AND");
        builder.push(if is_and_join { "TRUE" } else { "FALSE" });
        return;
    }
    builder.push("(");
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            builder.push(separator);
        }
        render(builder, item, columns, negated);
    }
    builder.push(")");
}

/// Render the same qualified or bare identity selected by
/// `matches_resource_pattern`. Globs become anchored LIKE and `re:` becomes an
/// anchored POSIX regex. The id column is never NULL, so negation is ordinary.
fn render_id_match(
    builder: &mut QueryBuilder<Postgres>,
    id_column: &'static str,
    pattern: &str,
    negated: bool,
    resource_prefix: Option<&'static str>,
) {
    if let Some(regex) = pattern.strip_prefix("re:") {
        push_id_column(builder, id_column, resource_prefix);
        builder.push(" ");
        builder.push(if negated { "!~ " } else { "~ " });
        builder.push_bind(format!("^{regex}$"));
        return;
    }
    if pattern.contains('*') || pattern.contains('?') {
        // Glob → anchored LIKE. Escape LIKE metacharacters first, then map the
        // glob wildcards. `LIKE` is implicitly whole-string anchored, matching
        // the engine's `^…$` glob semantics.
        let like = glob_to_like(pattern);
        push_id_column(builder, id_column, resource_prefix);
        builder.push(" ");
        builder.push(if negated { "NOT LIKE " } else { "LIKE " });
        builder.push_bind(like);
        builder.push(" ESCAPE '\\'");
        return;
    }
    push_id_column(builder, id_column, resource_prefix);
    builder.push(" ");
    builder.push(if negated { "<> " } else { "= " });
    builder.push_bind(pattern.to_string());
}

fn push_id_column(
    builder: &mut QueryBuilder<Postgres>,
    id_column: &'static str,
    resource_prefix: Option<&'static str>,
) {
    if let Some(prefix) = resource_prefix {
        builder.push("(");
        builder.push_bind(prefix.to_string());
        builder.push(" || ");
    }
    builder.push(id_column);
    builder.push("::text");
    if resource_prefix.is_some() {
        builder.push(")");
    }
}

/// Translate a `matches_resource_pattern` glob into a `LIKE` pattern: escape the
/// LIKE metacharacters `\`, `%`, `_`, then map glob `*`→`%` and `?`→`_`.
fn glob_to_like(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    for ch in pattern.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '%' => out.push_str("\\%"),
            '_' => out.push_str("\\_"),
            '*' => out.push('%'),
            '?' => out.push('_'),
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access_control::domain::visibility::RowFacets;
    use sqlx::{Arguments, Execute};

    #[test]
    fn empty_boolean_groups_match_policy_under_negation() {
        let columns = VisibilityColumns {
            id: "id",
            object_type: "object_type",
            role_id: "role_id",
            site_id: "site_id",
            region_id: "region_id",
            tenant_id: "tenant_id",
            platform_id: "platform_id",
            cluster_id: "cluster_id",
            status: "status",
            inventory_attributes: None,
        };
        for predicate in [
            VisibilityPredicate::And(vec![]),
            VisibilityPredicate::Or(vec![]),
            VisibilityPredicate::Not(Box::new(VisibilityPredicate::And(vec![]))),
            VisibilityPredicate::Not(Box::new(VisibilityPredicate::Or(vec![]))),
        ] {
            let mut query = QueryBuilder::<Postgres>::new("");
            push_visibility_expr(&mut query, &predicate, &columns);
            let expected = if predicate.matches(&RowFacets::default()) {
                "(TRUE)"
            } else {
                "(FALSE)"
            };
            assert_eq!(query.sql(), expected);
        }
    }

    #[test]
    fn policy_value_is_bound_not_interpolated() {
        let columns = VisibilityColumns {
            id: "id",
            object_type: "object_type",
            role_id: "role_id",
            site_id: "site_id",
            region_id: "region_id",
            tenant_id: "tenant_id",
            platform_id: "platform_id",
            cluster_id: "cluster_id",
            status: "status",
            inventory_attributes: None,
        };
        let malicious = "x' OR TRUE; --";
        let predicate = VisibilityPredicate::Not(Box::new(VisibilityPredicate::Eq {
            facet: Facet::Status,
            value: malicious.to_owned(),
        }));
        let mut builder = QueryBuilder::<Postgres>::new("SELECT 1 WHERE ");
        push_visibility_expr(&mut builder, &predicate, &columns);
        assert!(!builder.sql().as_str().contains(malicious));
        let mut query = builder.build();
        assert_eq!(
            query
                .take_arguments()
                .expect("arguments encode")
                .expect("arguments present")
                .len(),
            1
        );
    }

    #[test]
    fn glob_translation_escapes_like_metacharacters() {
        assert_eq!(glob_to_like("dev-*"), "dev-%");
        assert_eq!(glob_to_like("host_?"), "host\\__");
        assert_eq!(glob_to_like("a%b*"), "a\\%b%");
    }

    #[test]
    fn inventory_attribute_equality_binds_key_and_value() {
        let columns = VisibilityColumns {
            id: "id",
            object_type: "object_type",
            role_id: "role_id",
            site_id: "site_id",
            region_id: "region_id",
            tenant_id: "tenant_id",
            platform_id: "platform_id",
            cluster_id: "cluster_id",
            status: "status",
            inventory_attributes: Some("row_attributes"),
        };
        let key = "device_type_id";
        let value = serde_json::Value::String("00000000-0000-7000-8000-000000000001".into());
        let predicate = VisibilityPredicate::InventoryAttributeEq {
            key: key.to_string(),
            value: value.clone(),
        };
        let mut query = QueryBuilder::<Postgres>::new("");
        push_visibility_expr(&mut query, &predicate, &columns);
        let sql = query.sql().as_str().to_owned();
        assert!(sql.contains("row_attributes ? $1"), "{sql}");
        assert!(sql.contains("row_attributes -> $2"), "{sql}");
        assert!(sql.contains("IS NOT DISTINCT FROM $3"), "{sql}");
        assert!(
            !sql.contains(key),
            "the key must be bound, not inlined: {sql}"
        );
        assert!(
            !sql.contains("00000000-0000-7000-8000-000000000001"),
            "the value must be bound, not inlined: {sql}"
        );

        let negated = VisibilityPredicate::Not(Box::new(predicate));
        let mut query = QueryBuilder::<Postgres>::new("");
        push_visibility_expr(&mut query, &negated, &columns);
        let sql = query.sql().as_str().to_owned();
        assert!(sql.contains("IS NOT TRUE OR"), "{sql}");
        assert!(sql.contains("IS DISTINCT FROM $3"), "{sql}");
    }

    #[test]
    fn inventory_attribute_leaf_without_a_projection_renders_false() {
        let columns = VisibilityColumns {
            id: "id",
            object_type: "object_type",
            role_id: "role_id",
            site_id: "site_id",
            region_id: "region_id",
            tenant_id: "tenant_id",
            platform_id: "platform_id",
            cluster_id: "cluster_id",
            status: "status",
            inventory_attributes: None,
        };
        let leaf = VisibilityPredicate::InventoryAttributeEq {
            key: "object_types".to_string(),
            value: serde_json::json!(["dcim.device"]),
        };
        for predicate in [leaf.clone(), VisibilityPredicate::Not(Box::new(leaf))] {
            let mut query = QueryBuilder::<Postgres>::new("");
            push_visibility_expr(&mut query, &predicate, &columns);
            assert_eq!(query.sql(), "(FALSE)");
        }
    }
}
