use async_trait::async_trait;
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, QueryBuilder, Row};
use uuid::Uuid;

use super::repository::{
    AccessIdentityPage, ROLE_ASSIGNMENT_COLUMNS, ROLE_ASSIGNMENT_SEARCH_COLUMNS,
    RoleAssignmentFilter, RoleAssignmentRepository, push_identity_terms,
};
use crate::access_control::domain::RoleAssignment;
use crate::errors::AppError;
use crate::search::domain::push_label_rank_order_by;
use crate::shared::list_query::{WhereState, push_order_by, push_uuid_in};
use crate::shared::pagination::PageResult;
use crate::shared::pagination::{clamp_limit, clamp_offset};

#[derive(Debug, Clone)]
pub struct SqlxRoleAssignmentRepository {
    pool: PgPool,
}

/// SQL of one assignment's display identity: its role and its subject.
///
/// This expression is also the portal-search source's rank label, so the
/// database order and the in-memory merge rank the identical string.
const ROLE_ASSIGNMENT_LABEL_SQL: &str =
    "COALESCE(r.name, '') || ' → ' || COALESCE(u.username, g.name, '')";

/// One role assignment as portal search sees it: the assignment id, the human
/// label the query ranked, and the two identity parts a match snippet may show.
/// The role and subject uuids are not carried: they are neither matched nor
/// displayed.
#[derive(Debug, Clone)]
pub struct RoleAssignmentSearchRow {
    pub id: Uuid,
    pub label: String,
    pub role_name: String,
    pub subject_name: String,
}

impl SqlxRoleAssignmentRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn parse_assignment_row(row: &PgRow) -> Result<RoleAssignment, AppError> {
        Ok(RoleAssignment {
            id: row.try_get("id").map_err(|e| {
                AppError::Database(format!("Failed to read role assignment id: {}", e))
            })?,
            user_id: row.try_get("user_id").map_err(|e| {
                AppError::Database(format!("Failed to read role assignment user_id: {}", e))
            })?,
            group_id: row.try_get("group_id").map_err(|e| {
                AppError::Database(format!("Failed to read role assignment group_id: {}", e))
            })?,
            role_id: row.try_get("role_id").map_err(|e| {
                AppError::Database(format!("Failed to read role assignment role_id: {}", e))
            })?,
        })
    }

    fn parse_search_row(row: &PgRow) -> Result<RoleAssignmentSearchRow, AppError> {
        Ok(RoleAssignmentSearchRow {
            id: row.try_get("id").map_err(|e| {
                AppError::Database(format!("Failed to read role assignment id: {}", e))
            })?,
            label: row.try_get("label").map_err(|e| {
                AppError::Database(format!("Failed to read role assignment label: {}", e))
            })?,
            role_name: row.try_get("role_name").map_err(|e| {
                AppError::Database(format!("Failed to read role assignment role name: {}", e))
            })?,
            subject_name: row.try_get("subject_name").map_err(|e| {
                AppError::Database(format!("Failed to read role assignment subject: {}", e))
            })?,
        })
    }

    /// Emit the shared `FROM … JOIN …` clause of assignment queries.
    fn push_from(builder: &mut QueryBuilder<Postgres>) {
        builder.push(
            " FROM rbac_role_assignment ra \
             LEFT JOIN rbac_role r ON r.id = ra.role_id \
             LEFT JOIN identity_user u ON u.id = ra.user_id \
             LEFT JOIN identity_group g ON g.id = ra.group_id",
        );
    }

    /// One portal-search source over the assignment identity.
    ///
    /// `row_bound` is the caller's `offset + limit`: the shared rank order means
    /// a source must return the whole window, and `total` counts the same
    /// predicate after the caller's Role Read gate.
    pub async fn search_identities(
        &self,
        terms: &[&str],
        whole_query: &str,
        row_bound: u32,
    ) -> Result<AccessIdentityPage<RoleAssignmentSearchRow>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT ra.id, ");
        builder.push(ROLE_ASSIGNMENT_LABEL_SQL);
        builder.push(
            " AS label, r.name AS role_name, \
             COALESCE(u.username, g.name, '') AS subject_name",
        );
        Self::push_from(&mut builder);
        let mut where_state = WhereState::new();
        push_identity_terms(
            &mut builder,
            &mut where_state,
            ROLE_ASSIGNMENT_SEARCH_COLUMNS,
            terms,
        );
        push_label_rank_order_by(
            &mut builder,
            ROLE_ASSIGNMENT_LABEL_SQL,
            "ra.id",
            whole_query,
        );
        builder.push(" LIMIT ");
        builder.push_bind(i64::from(row_bound));

        let rows = builder.build().fetch_all(&self.pool).await.map_err(|e| {
            AppError::Database(format!(
                "Failed to search role assignments by identity: {}",
                e
            ))
        })?;

        let mut count_builder = QueryBuilder::<Postgres>::new("SELECT COUNT(*)::bigint");
        Self::push_from(&mut count_builder);
        let mut count_where = WhereState::new();
        push_identity_terms(
            &mut count_builder,
            &mut count_where,
            ROLE_ASSIGNMENT_SEARCH_COLUMNS,
            terms,
        );
        let total: i64 = count_builder
            .build_query_scalar()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| {
                AppError::Database(format!(
                    "Failed to count role assignments by identity: {}",
                    e
                ))
            })?;

        Ok(AccessIdentityPage {
            items: rows
                .iter()
                .map(Self::parse_search_row)
                .collect::<Result<Vec<RoleAssignmentSearchRow>, AppError>>()?,
            total,
        })
    }

    /// Emit the shared `FROM … JOIN …` and `WHERE` clause for assignment list
    /// queries. Reused verbatim by the page query and its count query so
    /// `total` stays in lockstep with `items`.
    fn push_from_and_where(builder: &mut QueryBuilder<Postgres>, filter: &RoleAssignmentFilter) {
        Self::push_from(builder);
        let mut where_state = WhereState::new();
        push_uuid_in(builder, &mut where_state, "ra.role_id", &filter.role_id);
        push_uuid_in(builder, &mut where_state, "ra.user_id", &filter.user_id);
        push_uuid_in(builder, &mut where_state, "ra.group_id", &filter.group_id);
        let wants_user = filter.subject_type.iter().any(|value| value == "user");
        let wants_group = filter.subject_type.iter().any(|value| value == "group");
        match (wants_user, wants_group) {
            (true, false) => {
                where_state.and(builder);
                builder.push("ra.user_id IS NOT NULL");
            }
            (false, true) => {
                where_state.and(builder);
                builder.push("ra.group_id IS NOT NULL");
            }
            _ => {}
        }
        if let Some(search) = filter.search.as_deref() {
            let pattern = format!("%{search}%");
            where_state.and(builder);
            builder.push("(r.name ILIKE ");
            builder.push_bind(pattern.clone());
            builder.push(" OR u.username ILIKE ");
            builder.push_bind(pattern.clone());
            builder.push(" OR u.email ILIKE ");
            builder.push_bind(pattern.clone());
            builder.push(" OR g.name ILIKE ");
            builder.push_bind(pattern.clone());
            builder.push(" OR ra.role_id::text ILIKE ");
            builder.push_bind(pattern.clone());
            builder.push(" OR ra.user_id::text ILIKE ");
            builder.push_bind(pattern.clone());
            builder.push(" OR ra.group_id::text ILIKE ");
            builder.push_bind(pattern);
            builder.push(")");
        }
    }
}

#[async_trait]
impl RoleAssignmentRepository for SqlxRoleAssignmentRepository {
    async fn list_assignments(&self) -> Result<Vec<RoleAssignment>, AppError> {
        self.list_assignments_filtered(RoleAssignmentFilter::default())
            .await
    }

    async fn list_assignments_filtered(
        &self,
        filter: RoleAssignmentFilter,
    ) -> Result<Vec<RoleAssignment>, AppError> {
        let mut builder =
            QueryBuilder::<Postgres>::new("SELECT ra.id, ra.user_id, ra.group_id, ra.role_id");
        Self::push_from_and_where(&mut builder, &filter);
        builder.push(" ORDER BY ra.id");
        let rows = builder.build().fetch_all(&self.pool).await.map_err(|e| {
            AppError::Database(format!("Failed to list filtered role assignments: {}", e))
        })?;

        rows.iter()
            .map(Self::parse_assignment_row)
            .collect::<Result<Vec<RoleAssignment>, AppError>>()
    }

    async fn list_assignments_page(
        &self,
        filter: RoleAssignmentFilter,
        limit: u32,
        offset: u32,
    ) -> Result<PageResult<RoleAssignment>, AppError> {
        let limit = clamp_limit(Some(limit));
        let offset = clamp_offset(Some(offset));

        let mut builder =
            QueryBuilder::<Postgres>::new("SELECT ra.id, ra.user_id, ra.group_id, ra.role_id");
        Self::push_from_and_where(&mut builder, &filter);
        push_order_by(
            &mut builder,
            ROLE_ASSIGNMENT_COLUMNS,
            filter.sort.as_ref(),
            "ra.id",
        );
        builder.push(" LIMIT ");
        builder.push_bind(limit as i64);
        builder.push(" OFFSET ");
        builder.push_bind(offset as i64);

        let rows = builder.build().fetch_all(&self.pool).await.map_err(|e| {
            AppError::Database(format!("Failed to list role assignments page: {}", e))
        })?;

        let mut count_builder = QueryBuilder::<Postgres>::new("SELECT COUNT(*)::bigint");
        Self::push_from_and_where(&mut count_builder, &filter);
        let total: i64 = count_builder
            .build_query_scalar()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to count role assignments: {}", e)))?;

        let total = u64::try_from(total)
            .map_err(|_| AppError::Internal("Role assignments total count overflow".to_string()))?;

        Ok(PageResult {
            items: rows
                .iter()
                .map(Self::parse_assignment_row)
                .collect::<Result<Vec<RoleAssignment>, AppError>>()?,
            total,
            limit,
            offset,
        })
    }

    async fn create_assignment(
        &self,
        assignment: RoleAssignment,
    ) -> Result<RoleAssignment, AppError> {
        let row = sqlx::query(
            r#"
            INSERT INTO rbac_role_assignment (id, user_id, group_id, role_id)
            VALUES ($1, $2, $3, $4)
            RETURNING id, user_id, group_id, role_id
            "#,
        )
        .bind(assignment.id)
        .bind(assignment.user_id)
        .bind(assignment.group_id)
        .bind(assignment.role_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create role assignment: {}", e)))?;

        Self::parse_assignment_row(&row)
    }

    async fn delete_assignment(&self, assignment_id: Uuid) -> Result<bool, AppError> {
        let result = sqlx::query("DELETE FROM rbac_role_assignment WHERE id = $1")
            .bind(assignment_id)
            .execute(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to delete role assignment: {}", e)))?;

        Ok(result.rows_affected() > 0)
    }
}
