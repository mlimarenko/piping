//! Row-level visibility of one audit event's recorded target.
//!
//! The public audit read answers with recorded event-time labels, and those
//! labels are identities. Blanking a live label after pagination would still
//! let the page, its total, its search matches, the target lookup and a direct
//! read disclose the identity of a row the caller may not read. The scope is
//! therefore a predicate on the same candidate set — applied before search,
//! count, ordering, limit and offset — and the same predicate serves the target
//! lookup and the single-event read.
//!
//! Scope rules ([`AuditTargetScope`]):
//!
//! - a recorded inventory type is visible only while the row exists and the
//!   caller's compiled typed predicate admits it;
//! - a host recorded without a kind (`connection_target`, `connection_session`)
//!   is visible only when its id resolves to one host kind and that kind's
//!   compiled predicate (Inventory AND connection target) admits it; an id
//!   present in both host tables is refused instead of resolved by precedence;
//! - an unrestricted inventory/host leg (`Always`) emits no test and keeps
//!   historical events whose target row was deleted;
//! - a sync job must still resolve to a persisted source. A source-scoped
//!   reader also needs the current provider/domain pair to match one that
//!   passed the request's source policy;
//! - a `Never` type is hidden outright: the recorded target belongs to a surface
//!   whose own read authorization this caller lacks (a connection-config record
//!   requires a config-context read), so no row can make it visible.
//!
//! Inventory tables come from the content-type registry and every value is
//! bound; no recorded string becomes an SQL identifier.

use sqlx::{Postgres, QueryBuilder};
use uuid::Uuid;

use crate::access_control::domain::VisibilityPredicate;
use crate::inventory::domain::content_type::ContentTypeDef;
use crate::inventory::infrastructure::persistence::repositories::object_ref_resolver::object_ref_visibility_columns;
use crate::inventory::infrastructure::persistence::repositories::visibility_sql::push_visibility_expr;

/// The host persisted by a `connections_session` row the event names.
const SESSION_HOST_ID: &str = "(SELECT session_target.target_id FROM connections_session session_target WHERE session_target.id = audit_event.target_id)";

/// One host kind a connected host id may resolve to.
#[derive(Debug, Clone, PartialEq)]
pub struct AuditTargetHost {
    /// Registry row of the kind; its table is the only identifier this module
    /// interpolates.
    pub definition: &'static ContentTypeDef,
    /// The caller's compiled predicate for that kind.
    pub predicate: VisibilityPredicate,
}

/// What a recorded audit target type resolves to.
#[derive(Debug, Clone, PartialEq)]
pub enum AuditTargetScope {
    /// A registered inventory row.
    Row {
        definition: &'static ContentTypeDef,
        predicate: VisibilityPredicate,
    },
    /// A host offered for connection, recorded without its kind.
    Host {
        device: AuditTargetHost,
        virtual_machine: AuditTargetHost,
    },
    /// A connection session whose persisted target is the host identity.
    Session {
        device: AuditTargetHost,
        virtual_machine: AuditTargetHost,
    },
    /// The source of a persisted sync job. `None` requires only the live join
    /// when the reader is unrestricted; `Some` requires an approved pair too.
    SyncJobSource {
        readable_pairs: Option<Vec<(Uuid, Uuid)>>,
    },
    /// No target of this recorded type is visible to the caller, independent of
    /// the row: the caller lacks the separate authorization the target's own
    /// read requires (a connection-config record is a config-context read, not
    /// part of inventory scope).
    Never,
}

/// One rule: the exact recorded `audit_event.target_type` and how its target
/// row is scoped.
#[derive(Debug, Clone, PartialEq)]
pub struct AuditTargetRule {
    target_type: String,
    scope: AuditTargetScope,
}

impl AuditTargetRule {
    #[must_use]
    pub fn new(target_type: impl Into<String>, scope: AuditTargetScope) -> Self {
        Self {
            target_type: target_type.into(),
            scope,
        }
    }
}

/// The target visibility of one public audit read. Absent (`None` in the
/// filter) means no restriction: an internal audit consumer that resolves no
/// request never narrows its authority by accident.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AuditTargetVisibility {
    rules: Vec<AuditTargetRule>,
}

impl AuditTargetVisibility {
    #[must_use]
    pub fn new(rules: Vec<AuditTargetRule>) -> Self {
        Self { rules }
    }

    /// Whether any rule can hide a recorded target. An unrestricted rule (a
    /// constant `Always`, or a host whose every kind is unrestricted) hides
    /// nothing and emits no SQL.
    #[must_use]
    pub fn hides_anything(&self) -> bool {
        self.rules.iter().any(|rule| match &rule.scope {
            AuditTargetScope::Never | AuditTargetScope::SyncJobSource { .. } => true,
            AuditTargetScope::Row { predicate, .. } => !predicate.is_always(),
            AuditTargetScope::Host {
                device,
                virtual_machine,
            }
            | AuditTargetScope::Session {
                device,
                virtual_machine,
            } => !(device.predicate.is_always() && virtual_machine.predicate.is_always()),
        })
    }
}

/// Append `" AND NOT (<hidden target test>)"`. Call only when a `WHERE` clause
/// and a predicate already exist (the single-event read and the target lookup).
pub fn push_target_visibility_and(
    builder: &mut QueryBuilder<Postgres>,
    visibility: &AuditTargetVisibility,
) {
    if !visibility.hides_anything() {
        return;
    }
    builder.push(" AND ");
    push_target_visibility_expr(builder, visibility);
}

/// Push the parenthesized `NOT (<hidden target test>)` expression with no
/// leading connector, for a filter that owns its own `WHERE`/`AND` separator.
/// Every leaf is two-valued, so the negation never becomes SQL `NULL` and never
/// drops an unrelated row.
pub fn push_target_visibility_expr(
    builder: &mut QueryBuilder<Postgres>,
    visibility: &AuditTargetVisibility,
) {
    let mut hidden_types: Vec<String> = Vec::new();
    let mut row_tests: Vec<(&str, &VisibilityPredicate, &'static ContentTypeDef)> = Vec::new();
    let mut host_tests: Vec<(&str, bool, &AuditTargetHost, &AuditTargetHost)> = Vec::new();
    let mut sync_job_tests = Vec::new();
    for rule in &visibility.rules {
        match &rule.scope {
            AuditTargetScope::Row {
                definition,
                predicate,
            } => {
                if predicate.is_always() {
                    continue;
                }
                if predicate.is_never() {
                    hidden_types.push(rule.target_type.clone());
                } else {
                    row_tests.push((&rule.target_type, predicate, definition));
                }
            }
            AuditTargetScope::Never => hidden_types.push(rule.target_type.clone()),
            AuditTargetScope::SyncJobSource { readable_pairs } => {
                sync_job_tests.push((rule.target_type.as_str(), readable_pairs.as_deref()));
            }
            AuditTargetScope::Host {
                device,
                virtual_machine,
            }
            | AuditTargetScope::Session {
                device,
                virtual_machine,
            } => {
                if device.predicate.is_always() && virtual_machine.predicate.is_always() {
                    continue;
                }
                if device.predicate.is_never() && virtual_machine.predicate.is_never() {
                    hidden_types.push(rule.target_type.clone());
                } else {
                    let session = matches!(rule.scope, AuditTargetScope::Session { .. });
                    host_tests.push((&rule.target_type, session, device, virtual_machine));
                }
            }
        }
    }
    if hidden_types.is_empty()
        && row_tests.is_empty()
        && host_tests.is_empty()
        && sync_job_tests.is_empty()
    {
        return;
    }
    builder.push("NOT (");
    let mut first = true;
    if !hidden_types.is_empty() {
        builder
            .push("coalesce(audit_event.target_type, '') = ANY(")
            .push_bind(hidden_types)
            .push(")");
        first = false;
    }
    for (target_type, predicate, definition) in row_tests {
        if !first {
            builder.push(" OR ");
        }
        first = false;
        push_type_test(builder, target_type);
        builder.push(" AND NOT ");
        push_row_exists(
            builder,
            "audit_event.target_id",
            definition,
            Some(predicate),
        );
    }
    for (target_type, session, device, virtual_machine) in host_tests {
        if !first {
            builder.push(" OR ");
        }
        first = false;
        let id_expression = if session {
            SESSION_HOST_ID
        } else {
            "audit_event.target_id"
        };
        push_type_test(builder, target_type);
        builder.push(" AND NOT ");
        push_host_visible(builder, id_expression, device, virtual_machine);
    }
    for (target_type, readable_pairs) in sync_job_tests {
        if !first {
            builder.push(" OR ");
        }
        first = false;
        push_type_test(builder, target_type);
        builder.push(" AND NOT ");
        push_sync_job_source_exists(builder, readable_pairs);
    }
    builder.push(")");
}

fn push_sync_job_source_exists(
    builder: &mut QueryBuilder<Postgres>,
    readable_pairs: Option<&[(Uuid, Uuid)]>,
) {
    builder.push(
        "EXISTS (SELECT 1 FROM sync_job matched_job \
         JOIN sync_provider matched_source ON matched_source.id = matched_job.provider_id",
    );
    if let Some(pairs) = readable_pairs {
        // The arrays are zipped from pairs; neither column is a standalone allowlist.
        let (provider_ids, domain_ids): (Vec<_>, Vec<_>) = pairs.iter().copied().unzip();
        builder
            .push(" JOIN unnest(")
            .push_bind(provider_ids)
            .push("::uuid[], ")
            .push_bind(domain_ids)
            .push(
                "::uuid[]) AS approved(provider_id, domain_id) \
                 ON approved.provider_id = matched_source.id \
                 AND approved.domain_id = matched_source.domain_id",
            );
    }
    builder.push(" WHERE matched_job.id = audit_event.target_id)");
}

/// `(coalesce(audit_event.target_type, '') = $bound)`.
fn push_type_test(builder: &mut QueryBuilder<Postgres>, target_type: &str) {
    builder
        .push("(coalesce(audit_event.target_type, '') = ")
        .push_bind(target_type.to_owned())
        .push(")");
}

/// `EXISTS (SELECT 1 FROM <registry table> t WHERE t.id = <id> [AND <pred>])`.
fn push_row_exists(
    builder: &mut QueryBuilder<Postgres>,
    id_expression: &str,
    definition: &ContentTypeDef,
    predicate: Option<&VisibilityPredicate>,
) {
    builder
        .push("EXISTS (SELECT 1 FROM ")
        .push(definition.table)
        .push(" t WHERE t.id = ")
        .push(id_expression);
    if let Some(predicate) = predicate {
        builder.push(" AND ");
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(definition),
        );
    }
    builder.push(")");
}

/// A host row matches when it exists and its predicate admits it; a `Never`
/// leg matches no row and an `Always` leg only requires existence.
fn push_host_match(
    builder: &mut QueryBuilder<Postgres>,
    id_expression: &str,
    host: &AuditTargetHost,
) {
    if host.predicate.is_never() {
        builder.push("FALSE");
        return;
    }
    let predicate = (!host.predicate.is_always()).then_some(&host.predicate);
    push_row_exists(builder, id_expression, host.definition, predicate);
}

/// Visible host id: exactly one kind exists for the id and that kind admits it.
/// An id present in both host tables is admitted only when both kinds admit it,
/// so a shared id is never resolved by precedence.
fn push_host_visible(
    builder: &mut QueryBuilder<Postgres>,
    id_expression: &str,
    device: &AuditTargetHost,
    virtual_machine: &AuditTargetHost,
) {
    builder.push("((");
    push_host_match(builder, id_expression, device);
    builder.push(" AND (NOT ");
    push_row_exists(builder, id_expression, virtual_machine.definition, None);
    builder.push(" OR ");
    push_host_match(builder, id_expression, virtual_machine);
    builder.push(")) OR (");
    push_host_match(builder, id_expression, virtual_machine);
    builder.push(" AND (NOT ");
    push_row_exists(builder, id_expression, device.definition, None);
    builder.push(" OR ");
    push_host_match(builder, id_expression, device);
    builder.push(")))");
}
