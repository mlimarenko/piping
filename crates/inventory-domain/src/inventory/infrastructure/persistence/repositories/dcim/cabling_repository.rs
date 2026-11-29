//! Piping-native cabling workstation read model.
//!
//! This module intentionally exposes endpoint/trace language instead of raw
//! NetBox cable internals. SQL is built only from the endpoint definitions below;
//! user input is passed through binds.
//!
//! Two decisions decide a rendered row, and neither is inherited from the other:
//! the endpoint kind's own row predicate decides whether the endpoint enters the
//! union, and the referenced class's own predicate decides whether the row carries
//! that reference's name, status and colour. A hidden reference keeps its
//! structural id — the endpoint stays readable — and contributes no label, so
//! search and ordering over the projected aliases cannot disclose it either.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, QueryBuilder, Row};
use uuid::Uuid;

use super::super::object_ref_resolver::object_ref_visibility_columns;
use super::super::visibility_sql::{VisibilityColumns, push_visibility_expr};
use crate::access_control::domain::VisibilityPredicate;
use crate::errors::AppError;
use crate::inventory::domain::content_type;
use crate::inventory::domain::dcim::interface::InterfaceCableEnd;
use crate::shared::list_query::WhereState;
use crate::shared::pagination::clamp_limit;

/// Raw associations for graph preflight, without labels or trace expansion.
pub struct CableAssociation {
    pub kind: CableEndpointKind,
    pub endpoint_id: Uuid,
    pub cable_id: Uuid,
    /// Missing or invalid native sides cannot satisfy a selected-side assertion.
    pub end: Option<InterfaceCableEnd>,
}

/// A snapshot, not a predicate lock. A caller using this to authorize writes
/// must already hold hardware_graph::lock_hardware_graph before resource locks,
/// and retain it until commit. Read-only assessment instead reports its snapshot.
pub async fn observe_cable_associations(
    transaction: &mut sqlx::Transaction<'_, Postgres>,
    cable_ids: &[Uuid],
) -> Result<Vec<CableAssociation>, AppError> {
    let mut builder = QueryBuilder::<Postgres>::new(
        "SELECT endpoint_kind, endpoint_id, cable_id, cable_end FROM (",
    );
    // The write-side graph snapshot is not a caller read model: a cable writer
    // already holds the hardware graph, so it observes every native termination
    // instead of a caller's Inventory row scope.
    push_endpoint_union(&mut builder, &[], None)?;
    builder.push(") endpoints WHERE cable_id = ANY(");
    builder.push_bind(cable_ids);
    builder.push(")");
    let rows = builder.build().fetch_all(&mut **transaction).await?;
    rows.into_iter()
        .map(|row| {
            let kind: String = row.try_get("endpoint_kind")?;
            let end: Option<String> = row.try_get("cable_end")?;
            Ok(CableAssociation {
                kind: CableEndpointKind::parse(&kind)
                    .ok_or_else(|| AppError::Internal("unknown native endpoint kind".into()))?,
                endpoint_id: row.try_get("endpoint_id")?,
                cable_id: row.try_get("cable_id")?,
                end: end.and_then(|value| {
                    serde_json::from_value(serde_json::Value::String(value)).ok()
                }),
            })
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "kebab-case")]
pub enum CableEndpointKind {
    Interface,
    FrontPort,
    RearPort,
    ConsolePort,
    ConsoleServerPort,
    PowerPort,
    PowerOutlet,
    PowerFeed,
    CircuitTermination,
}

impl CableEndpointKind {
    /// Every endpoint kind the workstation indexes, in the canonical order the
    /// union renders. A caller compiles one typed row predicate per kind, so this
    /// is the closed set that decides what a caller's Inventory read reaches.
    pub const ALL: &'static [Self] = &[
        Self::Interface,
        Self::FrontPort,
        Self::RearPort,
        Self::ConsolePort,
        Self::ConsoleServerPort,
        Self::PowerPort,
        Self::PowerOutlet,
        Self::PowerFeed,
        Self::CircuitTermination,
    ];

    /// The registered Inventory content type of one endpoint kind. Every kind is a
    /// coarse public type in the content-type registry, so its typed row predicate
    /// is the identity and the discriminator only.
    pub const fn content_type_token(self) -> &'static str {
        match self {
            Self::Interface => "dcim.interface",
            Self::FrontPort => "dcim.frontport",
            Self::RearPort => "dcim.rearport",
            Self::ConsolePort => "dcim.consoleport",
            Self::ConsoleServerPort => "dcim.consoleserverport",
            Self::PowerPort => "dcim.powerport",
            Self::PowerOutlet => "dcim.poweroutlet",
            Self::PowerFeed => "dcim.powerfeed",
            Self::CircuitTermination => "circuits.circuittermination",
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Interface => "interface",
            Self::FrontPort => "front-port",
            Self::RearPort => "rear-port",
            Self::ConsolePort => "console-port",
            Self::ConsoleServerPort => "console-server-port",
            Self::PowerPort => "power-port",
            Self::PowerOutlet => "power-outlet",
            Self::PowerFeed => "power-feed",
            Self::CircuitTermination => "circuit-termination",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "interface" => Some(Self::Interface),
            "front-port" => Some(Self::FrontPort),
            "rear-port" => Some(Self::RearPort),
            "console-port" => Some(Self::ConsolePort),
            "console-server-port" => Some(Self::ConsoleServerPort),
            "power-port" => Some(Self::PowerPort),
            "power-outlet" => Some(Self::PowerOutlet),
            "power-feed" => Some(Self::PowerFeed),
            "circuit-termination" => Some(Self::CircuitTermination),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "kebab-case")]
pub enum CablingLinkState {
    Available,
    Cabled,
    MarkedConnected,
    Unknown,
}

impl CablingLinkState {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "available" => Some(Self::Available),
            "cabled" => Some(Self::Cabled),
            "marked-connected" => Some(Self::MarkedConnected),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "kebab-case")]
pub enum CablingTraceState {
    Complete,
    Incomplete,
    Split,
    Invalid,
    PositionConflict,
    Unsupported,
}

impl CablingTraceState {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "complete" => Some(Self::Complete),
            "incomplete" => Some(Self::Incomplete),
            "split" => Some(Self::Split),
            "invalid" => Some(Self::Invalid),
            "position-conflict" => Some(Self::PositionConflict),
            "unsupported" => Some(Self::Unsupported),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "kebab-case")]
pub enum CablingTraversal {
    Cable,
    FrontRearMap,
    PowerChain,
    CircuitHandOff,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "kebab-case")]
pub enum CablingIssueCode {
    OpenEnd,
    MultipleNextHops,
    DanglingReference,
    PositionMismatch,
    UnsupportedEndpoint,
    MarkedConnected,
    TraceTruncated,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct CablingEndpointRef {
    pub kind: CableEndpointKind,
    pub id: Uuid,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct CablingResourceLink {
    pub entity: String,
    pub id: Uuid,
    /// The referenced row's name, or `None` when the caller may not read that
    /// class: the id above is structural and always rendered.
    pub label: Option<String>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct CablingLocation {
    pub site: Option<CablingResourceLink>,
    pub rack: Option<CablingResourceLink>,
    pub location: Option<CablingResourceLink>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct CablingCableSummary {
    pub id: Uuid,
    /// The cable's label, or `None` when the caller may not read `dcim.cable`.
    pub label: Option<String>,
    /// The cable's status, or `None` when the caller may not read `dcim.cable`.
    pub status: Option<String>,
    pub color: Option<String>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct CablingEndpointItem {
    pub endpoint: CablingEndpointRef,
    pub parent: Option<CablingResourceLink>,
    pub location: CablingLocation,
    pub link_state: CablingLinkState,
    pub trace_state: Option<CablingTraceState>,
    pub cable: Option<CablingCableSummary>,
    pub related_links: Vec<CablingResourceLink>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct CablingTraceSegment {
    pub index: u16,
    pub traversal: CablingTraversal,
    pub from: CablingEndpointRef,
    pub to: Option<CablingEndpointRef>,
    pub cable: Option<CablingCableSummary>,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct CablingTraceIssue {
    pub code: CablingIssueCode,
    pub endpoint: Option<CablingEndpointRef>,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct CablingTraceSummary {
    pub hop_count: u16,
    pub cable_count: u16,
    pub issue_count: u16,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct CablingTrace {
    pub start: CablingEndpointRef,
    pub state: CablingTraceState,
    pub summary: CablingTraceSummary,
    pub segments: Vec<CablingTraceSegment>,
    pub issues: Vec<CablingTraceIssue>,
    pub related_links: Vec<CablingResourceLink>,
    pub generated_at: DateTime<Utc>,
}

type TraceEndpointKey = (CableEndpointKind, Uuid);
type TraceCandidate = (
    CablingTraversal,
    Option<CablingCableSummary>,
    CablingEndpointItem,
);

#[derive(Debug, Clone, Default)]
pub struct CablingEndpointFilter {
    pub query: Option<String>,
    pub endpoint_kind: Vec<CableEndpointKind>,
    pub site_id: Vec<Uuid>,
    pub rack_id: Vec<Uuid>,
    pub device_id: Vec<Uuid>,
    pub link_state: Vec<CablingLinkState>,
    pub trace_state: Vec<CablingTraceState>,
    pub issues_only: bool,
}

/// The canonical content type of the Device an interface or port hangs off. A
/// Device is also a connection target, so this predicate is the combined
/// Inventory + connection-target decision.
pub const CABLING_DEVICE_CONTENT_TYPE: &str = "dcim.device";

/// The canonical content type of a power feed's panel.
pub const CABLING_POWER_PANEL_CONTENT_TYPE: &str = "dcim.powerpanel";

/// The canonical content type of a circuit termination's circuit.
pub const CABLING_CIRCUIT_CONTENT_TYPE: &str = "circuits.circuit";

/// The canonical content type of the endpoint's site.
pub const CABLING_SITE_CONTENT_TYPE: &str = "dcim.site";

/// The canonical content type of the endpoint's rack.
pub const CABLING_RACK_CONTENT_TYPE: &str = "dcim.rack";

/// The canonical content type of the endpoint's location.
pub const CABLING_LOCATION_CONTENT_TYPE: &str = "dcim.location";

/// The canonical content type of the cable an endpoint terminates.
pub const CABLING_CABLE_CONTENT_TYPE: &str = "dcim.cable";

/// Everything one cabling read may render, compiled once per request.
///
/// `endpoints` is one typed coarse row predicate per endpoint kind: a hidden
/// endpoint never enters the union, and a kind absent from the map fails closed.
/// The named predicates scope the *labels* the union hydrates. A reference the
/// caller may not read keeps its structural id in the row — the endpoint stays
/// readable — and contributes no name, status or colour, so neither a result row,
/// a free-text search nor the list ordering can disclose it. `Always` renders as
/// the unfiltered join.
#[derive(Debug, Clone)]
pub struct CablingReadScope {
    pub endpoints: HashMap<CableEndpointKind, VisibilityPredicate>,
    pub device: VisibilityPredicate,
    pub power_panel: VisibilityPredicate,
    pub circuit: VisibilityPredicate,
    pub site: VisibilityPredicate,
    pub rack: VisibilityPredicate,
    pub location: VisibilityPredicate,
    pub cable: VisibilityPredicate,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait CablingRepository: Send + Sync {
    /// Search the endpoints the caller may read. `scope.endpoints` is one typed
    /// coarse row predicate per endpoint kind, applied inside that kind's union
    /// subselect, and the scope's reference predicates decide the names each row
    /// hydrates.
    async fn search_endpoints(
        &self,
        filter: CablingEndpointFilter,
        limit: Option<u32>,
        scope: &CablingReadScope,
    ) -> Result<Vec<CablingEndpointItem>, AppError>;

    /// Trace one endpoint inside the caller's readable set: a hidden start
    /// endpoint is absent, a hidden peer is never rendered, and a reference the
    /// caller may not read keeps its structural id without its label.
    async fn trace_endpoint(
        &self,
        kind: CableEndpointKind,
        id: Uuid,
        max_hops: u16,
        scope: &CablingReadScope,
    ) -> Result<Option<CablingTrace>, AppError>;
}

#[derive(Clone)]
pub struct SqlxCablingRepository {
    pool: PgPool,
}

impl SqlxCablingRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    async fn load_endpoint(
        &self,
        kind: CableEndpointKind,
        id: Uuid,
        scope: &CablingReadScope,
    ) -> Result<Option<CablingEndpointItem>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("");
        push_endpoint_union(&mut builder, &[kind], Some(scope))?;
        builder.push(" WHERE endpoint_id = ");
        builder.push_bind(id);
        builder.push(" LIMIT 1");

        let row = builder
            .build()
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load cabling endpoint: {e}")))?;
        row.as_ref().map(row_to_endpoint).transpose()
    }

    async fn cable_peers(
        &self,
        cable_id: Uuid,
        exclude_kind: CableEndpointKind,
        exclude_id: Uuid,
        scope: &CablingReadScope,
    ) -> Result<Vec<CablingEndpointItem>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("");
        push_endpoint_union(&mut builder, &[], Some(scope))?;
        builder.push(" WHERE cable_id = ");
        builder.push_bind(cable_id);
        builder.push(" AND NOT (endpoint_kind = ");
        builder.push_bind(exclude_kind.as_str());
        builder.push(" AND endpoint_id = ");
        builder.push_bind(exclude_id);
        builder.push(") ORDER BY endpoint_label LIMIT 3");

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load cable peers: {e}")))?;
        rows.iter().map(row_to_endpoint).collect()
    }

    async fn mapped_peers(
        &self,
        endpoint: &CablingEndpointItem,
        scope: &CablingReadScope,
    ) -> Result<Vec<(CablingTraversal, CablingEndpointItem)>, AppError> {
        match endpoint.endpoint.kind {
            CableEndpointKind::FrontPort => {
                let rows = sqlx::query(
                    "SELECT rear_port_id AS id FROM dcim_portmapping WHERE front_port_id = $1 ORDER BY rear_port_position LIMIT 3",
                )
                .bind(endpoint.endpoint.id)
                .fetch_all(&self.pool)
                .await
                .map_err(|e| AppError::Database(format!("Failed to load front/rear mapping: {e}")))?;
                let mut peers = Vec::new();
                for row in rows {
                    let id: Uuid = row.try_get("id").map_err(|e| {
                        AppError::Database(format!("Failed to read rear port mapping id: {e}"))
                    })?;
                    if let Some(peer) = self
                        .load_endpoint(CableEndpointKind::RearPort, id, scope)
                        .await?
                    {
                        peers.push((CablingTraversal::FrontRearMap, peer));
                    }
                }
                Ok(peers)
            }
            CableEndpointKind::RearPort => {
                let rows = sqlx::query(
                    "SELECT front_port_id AS id FROM dcim_portmapping WHERE rear_port_id = $1 ORDER BY front_port_position LIMIT 3",
                )
                .bind(endpoint.endpoint.id)
                .fetch_all(&self.pool)
                .await
                .map_err(|e| AppError::Database(format!("Failed to load rear/front mapping: {e}")))?;
                let mut peers = Vec::new();
                for row in rows {
                    let id: Uuid = row.try_get("id").map_err(|e| {
                        AppError::Database(format!("Failed to read front port mapping id: {e}"))
                    })?;
                    if let Some(peer) = self
                        .load_endpoint(CableEndpointKind::FrontPort, id, scope)
                        .await?
                    {
                        peers.push((CablingTraversal::FrontRearMap, peer));
                    }
                }
                Ok(peers)
            }
            CableEndpointKind::PowerPort => {
                let rows = sqlx::query(
                    "SELECT id FROM dcim_poweroutlet WHERE power_port_id = $1 ORDER BY name LIMIT 3",
                )
                .bind(endpoint.endpoint.id)
                .fetch_all(&self.pool)
                .await
                .map_err(|e| AppError::Database(format!("Failed to load power outlets: {e}")))?;
                let mut peers = Vec::new();
                for row in rows {
                    let id: Uuid = row.try_get("id").map_err(|e| {
                        AppError::Database(format!("Failed to read power outlet id: {e}"))
                    })?;
                    if let Some(peer) = self
                        .load_endpoint(CableEndpointKind::PowerOutlet, id, scope)
                        .await?
                    {
                        peers.push((CablingTraversal::PowerChain, peer));
                    }
                }
                Ok(peers)
            }
            CableEndpointKind::PowerOutlet => {
                let row = sqlx::query("SELECT power_port_id FROM dcim_poweroutlet WHERE id = $1")
                    .bind(endpoint.endpoint.id)
                    .fetch_optional(&self.pool)
                    .await
                    .map_err(|e| {
                        AppError::Database(format!("Failed to load power outlet upstream: {e}"))
                    })?;
                let Some(row) = row else {
                    return Ok(Vec::new());
                };
                let id: Option<Uuid> = row.try_get("power_port_id").ok().flatten();
                if let Some(id) = id
                    && let Some(peer) = self
                        .load_endpoint(CableEndpointKind::PowerPort, id, scope)
                        .await?
                {
                    return Ok(vec![(CablingTraversal::PowerChain, peer)]);
                }
                Ok(Vec::new())
            }
            _ => Ok(Vec::new()),
        }
    }
}

impl CablingRepository for SqlxCablingRepository {
    async fn search_endpoints(
        &self,
        filter: CablingEndpointFilter,
        limit: Option<u32>,
        scope: &CablingReadScope,
    ) -> Result<Vec<CablingEndpointItem>, AppError> {
        let limit = clamp_limit(limit).min(100) as i64;
        let mut builder = QueryBuilder::<Postgres>::new("");
        push_endpoint_union(&mut builder, &filter.endpoint_kind, Some(scope))?;
        push_endpoint_filters(&mut builder, &filter);
        builder.push(" ORDER BY parent_label NULLS LAST, endpoint_label LIMIT ");
        builder.push_bind(limit);

        let rows =
            builder.build().fetch_all(&self.pool).await.map_err(|e| {
                AppError::Database(format!("Failed to search cabling endpoints: {e}"))
            })?;
        rows.iter().map(row_to_endpoint).collect()
    }

    async fn trace_endpoint(
        &self,
        kind: CableEndpointKind,
        id: Uuid,
        max_hops: u16,
        scope: &CablingReadScope,
    ) -> Result<Option<CablingTrace>, AppError> {
        let Some(start) = self.load_endpoint(kind, id, scope).await? else {
            return Ok(None);
        };
        if kind == CableEndpointKind::CircuitTermination || kind == CableEndpointKind::PowerFeed {
            let issue = CablingTraceIssue {
                code: CablingIssueCode::UnsupportedEndpoint,
                endpoint: Some(start.endpoint.clone()),
                message: "Endpoint kind is indexed but not traversable in this workstation version"
                    .to_string(),
            };
            return Ok(Some(trace_from_parts(
                start,
                CablingTraceState::Unsupported,
                Vec::new(),
                vec![issue],
            )));
        }

        let mut current = start.clone();
        let mut segments = Vec::new();
        let mut issues = Vec::new();
        let mut seen = vec![(current.endpoint.kind, current.endpoint.id)];
        let mut cable_count = 0u16;
        let mut terminal_reached = false;

        for index in 0..max_hops {
            let mut next: Vec<TraceCandidate> = Vec::new();
            if let Some(cable) = current.cable.clone() {
                for peer in self
                    .cable_peers(cable.id, current.endpoint.kind, current.endpoint.id, scope)
                    .await?
                {
                    next.push((CablingTraversal::Cable, Some(cable.clone()), peer));
                }
            } else if current.link_state == CablingLinkState::MarkedConnected {
                issues.push(CablingTraceIssue {
                    code: CablingIssueCode::MarkedConnected,
                    endpoint: Some(current.endpoint.clone()),
                    message: "Endpoint is marked connected without a cable reference".to_string(),
                });
            }
            for (traversal, peer) in self.mapped_peers(&current, scope).await? {
                next.push((traversal, None, peer));
            }

            // A visited mapping peer proves only the incoming hop, not that
            // this endpoint's attached cable has another termination.
            let unpaired_cable = trace_has_unpaired_cable(&current, &next);
            let had_candidates = filter_unseen_trace_candidates(&mut next, &seen);
            if next.is_empty() {
                if had_candidates && !unpaired_cable && !segments.is_empty() && issues.is_empty() {
                    terminal_reached = true;
                    break;
                }
                issues.push(CablingTraceIssue {
                    code: CablingIssueCode::OpenEnd,
                    endpoint: Some(current.endpoint.clone()),
                    message: "No further cable, port map, or power-chain hop found".to_string(),
                });
                terminal_reached = true;
                break;
            }
            if next.len() > 1 {
                issues.push(CablingTraceIssue {
                    code: CablingIssueCode::MultipleNextHops,
                    endpoint: Some(current.endpoint.clone()),
                    message: "More than one next hop exists for this endpoint".to_string(),
                });
                let (traversal, cable, peer) = next.remove(0);
                if traversal == CablingTraversal::Cable {
                    cable_count = cable_count.saturating_add(1);
                }
                segments.push(CablingTraceSegment {
                    index,
                    traversal,
                    from: current.endpoint.clone(),
                    to: Some(peer.endpoint.clone()),
                    cable,
                    note: Some(
                        "First hop shown; additional branches are reported as an issue".to_string(),
                    ),
                });
                terminal_reached = true;
                break;
            }

            let (traversal, cable, peer) = next.remove(0);
            if traversal == CablingTraversal::Cable {
                cable_count = cable_count.saturating_add(1);
            }
            segments.push(CablingTraceSegment {
                index,
                traversal,
                from: current.endpoint.clone(),
                to: Some(peer.endpoint.clone()),
                cable,
                note: None,
            });
            seen.push((peer.endpoint.kind, peer.endpoint.id));
            current = peer;
        }
        push_trace_truncated_issue(&mut issues, terminal_reached, &current, max_hops);

        let state = trace_state_from_issues(&issues);
        let mut trace = trace_from_parts(start, state, segments, issues);
        trace.summary.cable_count = cable_count;
        Ok(Some(trace))
    }
}

fn trace_has_unpaired_cable(endpoint: &CablingEndpointItem, candidates: &[TraceCandidate]) -> bool {
    endpoint.cable.is_some()
        && !candidates
            .iter()
            .any(|(traversal, _, _)| *traversal == CablingTraversal::Cable)
}

fn filter_unseen_trace_candidates(
    candidates: &mut Vec<TraceCandidate>,
    seen: &[TraceEndpointKey],
) -> bool {
    let had_candidates = !candidates.is_empty();
    candidates.retain(|(_, _, peer)| !seen.contains(&(peer.endpoint.kind, peer.endpoint.id)));
    had_candidates
}

fn push_trace_truncated_issue(
    issues: &mut Vec<CablingTraceIssue>,
    terminal_reached: bool,
    current: &CablingEndpointItem,
    max_hops: u16,
) {
    if terminal_reached {
        return;
    }
    issues.push(CablingTraceIssue {
        code: CablingIssueCode::TraceTruncated,
        endpoint: Some(current.endpoint.clone()),
        message: format!(
            "Trace stopped after {max_hops} hops before a terminal endpoint was proven"
        ),
    });
}

fn trace_state_from_issues(issues: &[CablingTraceIssue]) -> CablingTraceState {
    if issues
        .iter()
        .any(|issue| issue.code == CablingIssueCode::MultipleNextHops)
    {
        CablingTraceState::Split
    } else if issues.iter().any(|issue| {
        matches!(
            issue.code,
            CablingIssueCode::MarkedConnected
                | CablingIssueCode::OpenEnd
                | CablingIssueCode::TraceTruncated
        )
    }) {
        CablingTraceState::Incomplete
    } else {
        CablingTraceState::Complete
    }
}

fn trace_from_parts(
    start: CablingEndpointItem,
    state: CablingTraceState,
    segments: Vec<CablingTraceSegment>,
    issues: Vec<CablingTraceIssue>,
) -> CablingTrace {
    let mut related_links = start.related_links.clone();
    if let Some(parent) = start.parent.clone() {
        related_links.push(parent);
    }
    let hop_count = u16::try_from(segments.len()).unwrap_or(u16::MAX);
    let issue_count = u16::try_from(issues.len()).unwrap_or(u16::MAX);
    CablingTrace {
        start: start.endpoint,
        state,
        summary: CablingTraceSummary {
            hop_count,
            cable_count: 0,
            issue_count,
        },
        segments,
        issues,
        related_links,
        generated_at: Utc::now(),
    }
}

/// The typed row scope of one endpoint kind inside its own union subselect. Each
/// kind's predicate was compiled against that kind's own registered token, so an
/// `object_type` constraint is already a compile-time constant and no column is
/// projected; `e` is the subselect's own table alias.
const ENDPOINT_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "e.id",
    object_type: "NULL::text",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

/// Push the `UNION ALL` of every requested endpoint kind.
///
/// With a caller scope, each subselect carries its own kind's row scope, so a
/// hidden endpoint never enters the union and no later filter can reveal it, and
/// every reference name it projects comes from that class's own scoped join.
/// `None` is the write-side graph snapshot, which is not a caller read model: it
/// filters neither endpoints nor references.
fn push_endpoint_union(
    builder: &mut QueryBuilder<Postgres>,
    kinds: &[CableEndpointKind],
    scope: Option<&CablingReadScope>,
) -> Result<(), AppError> {
    builder.push("SELECT * FROM (");
    for (index, spec) in endpoint_select_specs(kinds).into_iter().enumerate() {
        if index > 0 {
            builder.push(" UNION ALL ");
        }
        push_endpoint_select(builder, spec, scope)?;
    }
    builder.push(") cabling_endpoint");
    Ok(())
}

fn endpoint_select_specs(kinds: &[CableEndpointKind]) -> Vec<EndpointSelectSpec<'static>> {
    let mut parts = Vec::new();
    let include = |kind: CableEndpointKind| kinds.is_empty() || kinds.contains(&kind);

    if include(CableEndpointKind::Interface) {
        parts.push(EndpointSelectSpec {
            endpoint_kind: CableEndpointKind::Interface,
            kind: "interface",
            table: "dcim_interface",
            endpoint_label_sql: "COALESCE(NULLIF(e.label, ''), e.name)",
            parent_entity: "Devices",
            parent: EndpointParent::Device,
            parent_fk_sql: "e.device_id",
            device_id_sql: "e.device_id",
            site_id_sql: "e._site_id",
            rack_id_sql: "e._rack_id",
            location_id_sql: "e._location_id",
        });
    }
    for (kind, table) in [
        (CableEndpointKind::FrontPort, "dcim_frontport"),
        (CableEndpointKind::RearPort, "dcim_rearport"),
        (CableEndpointKind::ConsolePort, "dcim_consoleport"),
        (
            CableEndpointKind::ConsoleServerPort,
            "dcim_consoleserverport",
        ),
        (CableEndpointKind::PowerPort, "dcim_powerport"),
        (CableEndpointKind::PowerOutlet, "dcim_poweroutlet"),
    ] {
        if include(kind) {
            parts.push(EndpointSelectSpec {
                endpoint_kind: kind,
                kind: kind.as_str(),
                table,
                endpoint_label_sql: "COALESCE(NULLIF(e.label, ''), e.name)",
                parent_entity: "Devices",
                parent: EndpointParent::Device,
                parent_fk_sql: "e.device_id",
                device_id_sql: "e.device_id",
                site_id_sql: "e._site_id",
                rack_id_sql: "e._rack_id",
                location_id_sql: "e._location_id",
            });
        }
    }
    if include(CableEndpointKind::PowerFeed) {
        parts.push(EndpointSelectSpec {
            endpoint_kind: CableEndpointKind::PowerFeed,
            kind: "power-feed",
            table: "dcim_powerfeed",
            endpoint_label_sql: "e.name",
            parent_entity: "Power Panels",
            parent: EndpointParent::PowerPanel,
            parent_fk_sql: "e.power_panel_id",
            device_id_sql: "NULL::uuid",
            site_id_sql: "NULL::uuid",
            rack_id_sql: "e.rack_id",
            location_id_sql: "NULL::uuid",
        });
    }
    if include(CableEndpointKind::CircuitTermination) {
        parts.push(EndpointSelectSpec {
            endpoint_kind: CableEndpointKind::CircuitTermination,
            kind: "circuit-termination",
            table: "circuits_circuittermination",
            endpoint_label_sql: "('Termination ' || e.term_side)",
            parent_entity: "Circuits",
            parent: EndpointParent::Circuit,
            parent_fk_sql: "e.circuit_id",
            device_id_sql: "NULL::uuid",
            site_id_sql: "e._site_id",
            rack_id_sql: "NULL::uuid",
            location_id_sql: "e._location_id",
        });
    }
    parts
}

/// The reference class an endpoint kind's parent link points at. The parent keeps
/// the endpoint's structural foreign key either way; only its name is scoped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EndpointParent {
    Device,
    PowerPanel,
    Circuit,
}

impl EndpointParent {
    /// The class whose read predicate decides whether the parent's name renders.
    const fn content_type(self) -> &'static str {
        match self {
            Self::Device => CABLING_DEVICE_CONTENT_TYPE,
            Self::PowerPanel => CABLING_POWER_PANEL_CONTENT_TYPE,
            Self::Circuit => CABLING_CIRCUIT_CONTENT_TYPE,
        }
    }

    const fn table(self) -> &'static str {
        match self {
            Self::Device => "dcim_device",
            Self::PowerPanel => "dcim_powerpanel",
            Self::Circuit => "circuits_circuit",
        }
    }

    /// The column that names the parent row: a device and a panel carry `name`, a
    /// circuit is named by its `cid`.
    const fn label_sql(self) -> &'static str {
        match self {
            Self::Device | Self::PowerPanel => "t.name",
            Self::Circuit => "t.cid",
        }
    }
}

/// Push one endpoint subselect and, when a caller read is being served, its own
/// kind's row predicate. `None` for the whole scope is the write-side snapshot,
/// which filters nothing; a kind absent from the scope's map fails closed.
fn push_endpoint_select(
    builder: &mut QueryBuilder<Postgres>,
    spec: EndpointSelectSpec<'_>,
    scope: Option<&CablingReadScope>,
) -> Result<(), AppError> {
    push_endpoint_select_sql(builder, spec, scope)?;
    let Some(scope) = scope else {
        return Ok(());
    };
    builder.push(" WHERE ");
    match scope.endpoints.get(&spec.endpoint_kind) {
        Some(predicate) => push_visibility_expr(builder, predicate, &ENDPOINT_VISIBILITY_COLUMNS),
        None => {
            builder.push("FALSE");
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct EndpointSelectSpec<'a> {
    endpoint_kind: CableEndpointKind,
    kind: &'a str,
    table: &'a str,
    endpoint_label_sql: &'a str,
    parent_entity: &'a str,
    parent: EndpointParent,
    /// The endpoint's structural parent id; it is projected as-is, so a hidden
    /// parent keeps its id.
    parent_fk_sql: &'a str,
    device_id_sql: &'a str,
    site_id_sql: &'a str,
    rack_id_sql: &'a str,
    location_id_sql: &'a str,
}

/// One reference name under its referenced class's own row scope.
///
/// The join is a filtered subquery, never a bare join: a reference the caller may
/// not read (or one that no longer exists) matches no row, so the alias is NULL
/// and the projection renders no name. The structural id the join is keyed on
/// stays in the outer row. `None` is the write-side snapshot and filters nothing.
fn push_reference_label_join(
    builder: &mut QueryBuilder<Postgres>,
    content_type_token: &'static str,
    table: &'static str,
    label_sql: &'static str,
    alias: &'static str,
    predicate: Option<&VisibilityPredicate>,
) -> Result<(), AppError> {
    builder.push("LEFT JOIN (SELECT t.id, ");
    builder.push(label_sql);
    builder.push(" AS label FROM ");
    builder.push(table);
    builder.push(" t");
    if let Some(predicate) = predicate {
        let definition = content_type::by_token(content_type_token).ok_or_else(|| {
            AppError::Internal(format!(
                "Cabling reference content type {content_type_token} is not registered"
            ))
        })?;
        builder.push(" WHERE ");
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(definition),
        );
    }
    builder.push(") ");
    builder.push(alias);
    Ok(())
}

/// The cable summary's own scoped join: label, status and colour are all withheld
/// together when the caller may not read the cable, while `e.cable_id`,
/// `e.cable_end` and the derived state stay structural.
fn push_cable_label_join(
    builder: &mut QueryBuilder<Postgres>,
    predicate: Option<&VisibilityPredicate>,
) -> Result<(), AppError> {
    builder.push(
        "LEFT JOIN (SELECT t.id, COALESCE(NULLIF(t.label, ''), t.id::text) AS label, t.status, t.color FROM dcim_cable t",
    );
    if let Some(predicate) = predicate {
        let definition = content_type::by_token(CABLING_CABLE_CONTENT_TYPE).ok_or_else(|| {
            AppError::Internal("Cabling reference content type dcim.cable is not registered".into())
        })?;
        builder.push(" WHERE ");
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(definition),
        );
    }
    builder.push(") cable");
    Ok(())
}

fn push_endpoint_select_sql(
    builder: &mut QueryBuilder<Postgres>,
    spec: EndpointSelectSpec<'_>,
    scope: Option<&CablingReadScope>,
) -> Result<(), AppError> {
    let EndpointSelectSpec {
        endpoint_kind: _,
        kind,
        table,
        endpoint_label_sql,
        parent_entity,
        parent,
        parent_fk_sql,
        device_id_sql,
        site_id_sql,
        rack_id_sql,
        location_id_sql,
    } = spec;
    let parent_predicate = scope.map(|scope| match parent {
        EndpointParent::Device => &scope.device,
        EndpointParent::PowerPanel => &scope.power_panel,
        EndpointParent::Circuit => &scope.circuit,
    });

    builder.push("SELECT '");
    builder.push(kind);
    builder.push("'::text AS endpoint_kind, e.id AS endpoint_id, ");
    builder.push(endpoint_label_sql);
    builder.push("::text AS endpoint_label, '");
    builder.push(parent_entity);
    builder.push("'::text AS parent_entity, ");
    builder.push(parent_fk_sql);
    builder.push(" AS parent_id, p.label::text AS parent_label, ");
    builder.push(device_id_sql);
    builder.push(" AS device_id, COALESCE(");
    builder.push(site_id_sql);
    builder
        .push(", rack_key.site_id, loc_key.site_id) AS site_id, site.label::text AS site_name, ");
    builder.push(rack_id_sql);
    builder.push(" AS rack_id, rack.label::text AS rack_name, ");
    builder.push(location_id_sql);
    builder.push(" AS location_id, loc.label::text AS location_name, ");
    builder.push(
        "CASE WHEN e.cable_id IS NOT NULL THEN 'cabled' \
         WHEN e.mark_connected THEN 'marked-connected' ELSE 'available' END AS link_state, \
         CASE WHEN e.cable_id IS NOT NULL THEN 'complete' \
         WHEN e.mark_connected THEN 'incomplete' ELSE 'incomplete' END AS trace_state, \
         e.cable_id, e.cable_end::text AS cable_end, \
         cable.label::text AS cable_label, cable.status::text AS cable_status, \
         NULLIF(cable.color, '')::text AS cable_color FROM ",
    );
    builder.push(table);
    builder.push(" e ");

    push_reference_label_join(
        builder,
        parent.content_type(),
        parent.table(),
        parent.label_sql(),
        "p",
        parent_predicate,
    )?;
    builder.push(" ON p.id = ");
    builder.push(parent_fk_sql);
    builder.push(" ");

    push_cable_label_join(builder, scope.map(|scope| &scope.cable))?;
    builder.push(" ON cable.id = e.cable_id ");

    // Structural site/rack/location ids resolve through unfiltered id-only joins:
    // they are the row's own topology, not a reference name.
    builder.push("LEFT JOIN dcim_rack rack_key ON rack_key.id = ");
    builder.push(rack_id_sql);
    builder.push(" LEFT JOIN dcim_location loc_key ON loc_key.id = ");
    builder.push(location_id_sql);
    builder.push(" ");

    push_reference_label_join(
        builder,
        CABLING_RACK_CONTENT_TYPE,
        "dcim_rack",
        "t.name",
        "rack",
        scope.map(|scope| &scope.rack),
    )?;
    builder.push(" ON rack.id = ");
    builder.push(rack_id_sql);
    builder.push(" ");

    push_reference_label_join(
        builder,
        CABLING_LOCATION_CONTENT_TYPE,
        "dcim_location",
        "t.name",
        "loc",
        scope.map(|scope| &scope.location),
    )?;
    builder.push(" ON loc.id = ");
    builder.push(location_id_sql);
    builder.push(" ");

    push_reference_label_join(
        builder,
        CABLING_SITE_CONTENT_TYPE,
        "dcim_site",
        "t.name",
        "site",
        scope.map(|scope| &scope.site),
    )?;
    builder.push(" ON site.id = COALESCE(");
    builder.push(site_id_sql);
    builder.push(", rack_key.site_id, loc_key.site_id)");
    Ok(())
}

fn push_endpoint_filters(builder: &mut QueryBuilder<Postgres>, filter: &CablingEndpointFilter) {
    let mut where_state = WhereState::new();

    if let Some(query) = filter.query.as_deref() {
        where_state.and(builder);
        let pattern = format!("%{query}%");
        builder.push("(endpoint_label ILIKE ");
        builder.push_bind(pattern.clone());
        builder.push(" OR parent_label ILIKE ");
        builder.push_bind(pattern.clone());
        builder.push(" OR cable_label ILIKE ");
        builder.push_bind(pattern);
        builder.push(")");
    }

    push_uuid_filter(builder, &mut where_state, "site_id", &filter.site_id);
    push_uuid_filter(builder, &mut where_state, "rack_id", &filter.rack_id);
    push_uuid_filter(builder, &mut where_state, "device_id", &filter.device_id);

    if !filter.link_state.is_empty() {
        where_state.and(builder);
        builder.push("link_state = ANY(");
        let states: Vec<&str> = filter
            .link_state
            .iter()
            .map(|state| match state {
                CablingLinkState::Available => "available",
                CablingLinkState::Cabled => "cabled",
                CablingLinkState::MarkedConnected => "marked-connected",
                CablingLinkState::Unknown => "unknown",
            })
            .collect();
        builder.push_bind(states);
        builder.push(")");
    }
    if !filter.trace_state.is_empty() {
        where_state.and(builder);
        builder.push("trace_state = ANY(");
        let states: Vec<&str> = filter
            .trace_state
            .iter()
            .map(|state| match state {
                CablingTraceState::Complete => "complete",
                CablingTraceState::Incomplete => "incomplete",
                CablingTraceState::Split => "split",
                CablingTraceState::Invalid => "invalid",
                CablingTraceState::PositionConflict => "position-conflict",
                CablingTraceState::Unsupported => "unsupported",
            })
            .collect();
        builder.push_bind(states);
        builder.push(")");
    }
    if filter.issues_only {
        where_state.and(builder);
        builder.push("trace_state <> 'complete'");
    }
}

fn push_uuid_filter(
    builder: &mut QueryBuilder<Postgres>,
    state: &mut WhereState,
    column: &'static str,
    values: &[Uuid],
) {
    if values.is_empty() {
        return;
    }
    state.and(builder);
    builder.push(column);
    builder.push(" = ANY(");
    builder.push_bind(values.to_vec());
    builder.push(")");
}

fn row_to_endpoint(row: &PgRow) -> Result<CablingEndpointItem, AppError> {
    let kind_raw: String = row
        .try_get("endpoint_kind")
        .map_err(|e| AppError::Database(format!("Failed to read cabling endpoint kind: {e}")))?;
    let kind = CableEndpointKind::parse(&kind_raw)
        .ok_or_else(|| AppError::Database(format!("Unknown cabling endpoint kind {kind_raw}")))?;
    let link_raw: String = row
        .try_get("link_state")
        .map_err(|e| AppError::Database(format!("Failed to read cabling link state: {e}")))?;
    let link_state = CablingLinkState::parse(&link_raw)
        .ok_or_else(|| AppError::Database(format!("Unknown cabling link state {link_raw}")))?;
    let trace_raw: Option<String> = row.try_get("trace_state").ok();
    let trace_state = trace_raw.as_deref().and_then(CablingTraceState::parse);
    let endpoint = CablingEndpointRef {
        kind,
        id: row
            .try_get("endpoint_id")
            .map_err(|e| AppError::Database(format!("Failed to read endpoint id: {e}")))?,
        label: row
            .try_get("endpoint_label")
            .map_err(|e| AppError::Database(format!("Failed to read endpoint label: {e}")))?,
    };
    let parent = link_from_row(row, "parent_entity", "parent_id", "parent_label")?;
    let site = link_from_row_const_entity(row, "Sites", "site_id", "site_name")?;
    let rack = link_from_row_const_entity(row, "Racks", "rack_id", "rack_name")?;
    let location = link_from_row_const_entity(row, "Locations", "location_id", "location_name")?;
    // A cable the caller may not read keeps `cable_id` and loses all three of its
    // descriptive columns together; nothing is invented in their place.
    let cable = row
        .try_get::<Option<Uuid>, _>("cable_id")
        .ok()
        .flatten()
        .map(|id| CablingCableSummary {
            id,
            label: row
                .try_get::<Option<String>, _>("cable_label")
                .ok()
                .flatten()
                .filter(|label| !label.is_empty()),
            status: row
                .try_get::<Option<String>, _>("cable_status")
                .ok()
                .flatten(),
            color: row
                .try_get::<Option<String>, _>("cable_color")
                .ok()
                .flatten(),
        });
    let mut related_links = Vec::new();
    if let Some(parent) = parent.clone() {
        related_links.push(parent);
    }
    if let Some(cable) = &cable {
        related_links.push(CablingResourceLink {
            entity: "Cables".to_string(),
            id: cable.id,
            label: cable.label.clone(),
        });
    }
    Ok(CablingEndpointItem {
        endpoint,
        parent,
        location: CablingLocation {
            site,
            rack,
            location,
        },
        link_state,
        trace_state,
        cable,
        related_links,
    })
}

/// A structural link: the id is the row's own foreign key and is always rendered,
/// while the label is `None` unless the referenced class is readable.
fn link_from_row(
    row: &PgRow,
    entity_col: &str,
    id_col: &str,
    label_col: &str,
) -> Result<Option<CablingResourceLink>, AppError> {
    let Some(id) = row.try_get::<Option<Uuid>, _>(id_col).ok().flatten() else {
        return Ok(None);
    };
    let entity: String = row
        .try_get(entity_col)
        .map_err(|e| AppError::Database(format!("Failed to read cabling link entity: {e}")))?;
    let label = row.try_get::<Option<String>, _>(label_col).ok().flatten();
    Ok(Some(CablingResourceLink { entity, id, label }))
}

fn link_from_row_const_entity(
    row: &PgRow,
    entity: &str,
    id_col: &str,
    label_col: &str,
) -> Result<Option<CablingResourceLink>, AppError> {
    let Some(id) = row.try_get::<Option<Uuid>, _>(id_col).ok().flatten() else {
        return Ok(None);
    };
    let label = row.try_get::<Option<String>, _>(label_col).ok().flatten();
    Ok(Some(CablingResourceLink {
        entity: entity.to_string(),
        id,
        label,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_endpoint(kind: CableEndpointKind, id: Uuid, label: &str) -> CablingEndpointItem {
        CablingEndpointItem {
            endpoint: CablingEndpointRef {
                kind,
                id,
                label: label.to_string(),
            },
            parent: None,
            location: CablingLocation {
                site: None,
                rack: None,
                location: None,
            },
            link_state: CablingLinkState::Available,
            trace_state: Some(CablingTraceState::Incomplete),
            cable: None,
            related_links: Vec::new(),
        }
    }

    #[test]
    fn parses_public_endpoint_kinds_only() {
        assert_eq!(
            CableEndpointKind::parse("front-port"),
            Some(CableEndpointKind::FrontPort)
        );
        assert_eq!(CableEndpointKind::parse("cable_end"), None);
        assert_eq!(CableEndpointKind::parse("termination_type_id"), None);
    }

    #[test]
    fn trace_unpaired_cable_is_not_hidden_by_a_visited_mapping_peer() {
        let front = test_endpoint(CableEndpointKind::FrontPort, Uuid::from_u128(1), "front");
        let mut rear = test_endpoint(CableEndpointKind::RearPort, Uuid::from_u128(2), "rear");
        rear.cable = Some(CablingCableSummary {
            id: Uuid::from_u128(3),
            label: Some("unpaired".to_string()),
            status: Some("connected".to_string()),
            color: None,
        });
        let mut candidates = vec![(CablingTraversal::FrontRearMap, None, front.clone())];

        assert!(trace_has_unpaired_cable(&rear, &candidates));
        assert!(filter_unseen_trace_candidates(
            &mut candidates,
            &[(front.endpoint.kind, front.endpoint.id)],
        ));
        assert!(candidates.is_empty());
    }

    #[test]
    fn trace_incoming_cable_backedge_still_proves_a_paired_terminal() {
        let peer = test_endpoint(CableEndpointKind::RearPort, Uuid::from_u128(1), "rear");
        let mut terminal = test_endpoint(CableEndpointKind::Interface, Uuid::from_u128(2), "eth0");
        let cable = CablingCableSummary {
            id: Uuid::from_u128(3),
            label: Some("paired".to_string()),
            status: Some("connected".to_string()),
            color: None,
        };
        terminal.cable = Some(cable.clone());
        let mut candidates = vec![(CablingTraversal::Cable, Some(cable), peer.clone())];

        // Capture cable pairing before the visited incoming peer is removed.
        assert!(!trace_has_unpaired_cable(&terminal, &candidates));
        assert!(filter_unseen_trace_candidates(
            &mut candidates,
            &[(peer.endpoint.kind, peer.endpoint.id)],
        ));
        assert!(candidates.is_empty());
    }

    #[test]
    fn trace_mapping_terminal_without_an_attached_cable_is_not_unpaired() {
        let front = test_endpoint(CableEndpointKind::FrontPort, Uuid::from_u128(1), "front");
        let rear = test_endpoint(CableEndpointKind::RearPort, Uuid::from_u128(2), "rear");
        let candidates = vec![(CablingTraversal::FrontRearMap, None, front)];

        assert!(!trace_has_unpaired_cable(&rear, &candidates));
        assert!(!trace_has_unpaired_cable(&rear, &[]));
    }

    #[test]
    fn trace_candidate_filter_removes_seen_backedges_before_split_or_segment() {
        let seen_id = Uuid::from_u128(1);
        let current_id = Uuid::from_u128(2);
        let mut candidates = vec![(
            CablingTraversal::Cable,
            None,
            test_endpoint(CableEndpointKind::Interface, seen_id, "eth0"),
        )];
        let seen = vec![
            (CableEndpointKind::Interface, seen_id),
            (CableEndpointKind::Interface, current_id),
        ];

        let had_candidates = filter_unseen_trace_candidates(&mut candidates, &seen);

        assert!(had_candidates);
        assert!(
            candidates.is_empty(),
            "seen cable peer must be filtered before split/open-end handling"
        );
    }

    #[test]
    fn trace_candidate_filter_preserves_multiple_unseen_forward_candidates() {
        let seen_id = Uuid::from_u128(1);
        let rear_id = Uuid::from_u128(2);
        let other_id = Uuid::from_u128(3);
        let mut candidates = vec![
            (
                CablingTraversal::Cable,
                None,
                test_endpoint(CableEndpointKind::Interface, seen_id, "eth0"),
            ),
            (
                CablingTraversal::FrontRearMap,
                None,
                test_endpoint(CableEndpointKind::RearPort, rear_id, "rear-1"),
            ),
            (
                CablingTraversal::Cable,
                None,
                test_endpoint(CableEndpointKind::Interface, other_id, "eth1"),
            ),
        ];

        let had_candidates = filter_unseen_trace_candidates(
            &mut candidates,
            &[(CableEndpointKind::Interface, seen_id)],
        );

        assert!(had_candidates);
        assert_eq!(
            candidates.len(),
            2,
            "multiple unseen next hops must remain available for true split detection"
        );
        assert!(candidates.iter().all(|(_, _, peer)| {
            (peer.endpoint.kind, peer.endpoint.id) != (CableEndpointKind::Interface, seen_id)
        }));
    }

    #[test]
    fn hop_budget_exhaustion_after_first_hop_is_incomplete_not_complete() {
        let current = test_endpoint(CableEndpointKind::FrontPort, Uuid::from_u128(2), "panel-1");
        let mut issues = Vec::new();

        push_trace_truncated_issue(&mut issues, false, &current, 1);

        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].code, CablingIssueCode::TraceTruncated);
        assert_eq!(
            trace_state_from_issues(&issues),
            CablingTraceState::Incomplete
        );
        assert!(
            issues[0].message.contains("1 hops"),
            "truncation issue should name the exhausted caller budget"
        );
    }

    #[test]
    fn proven_terminal_trace_does_not_add_truncation_issue() {
        let current = test_endpoint(CableEndpointKind::Interface, Uuid::from_u128(3), "eth1");
        let mut issues = Vec::new();

        push_trace_truncated_issue(&mut issues, true, &current, 1);

        assert!(issues.is_empty());
        assert_eq!(
            trace_state_from_issues(&issues),
            CablingTraceState::Complete
        );
    }

    #[test]
    fn public_endpoint_item_serialization_excludes_netbox_internals() {
        let item = CablingEndpointItem {
            endpoint: CablingEndpointRef {
                kind: CableEndpointKind::Interface,
                id: Uuid::nil(),
                label: "eth0".to_string(),
            },
            parent: None,
            location: CablingLocation {
                site: None,
                rack: None,
                location: None,
            },
            link_state: CablingLinkState::Available,
            trace_state: Some(CablingTraceState::Incomplete),
            cable: None,
            related_links: Vec::new(),
        };

        let json = serde_json::to_value(item).expect("serialize endpoint item");
        let text = json.to_string();
        for forbidden in [
            "cable_end",
            "_path_id",
            "path",
            "positions",
            "cable_positions",
            "termination_type_id",
            "termination_id",
            "connector",
        ] {
            assert!(
                !text.contains(forbidden),
                "public cabling DTO leaked {forbidden}: {text}"
            );
        }
    }

    /// The rendered union SQL of one endpoint-kind selection, without a caller
    /// read scope: this is the exact text the write-side snapshot generates.
    fn endpoint_union_sql_for_test(kinds: &[CableEndpointKind]) -> String {
        let mut builder = QueryBuilder::<Postgres>::new("");
        push_endpoint_union(&mut builder, kinds, None).expect("the snapshot union is static SQL");
        builder.sql().as_str().to_owned()
    }

    #[test]
    fn endpoint_union_sql_uses_table_safe_label_expressions() {
        let interface_sql = endpoint_union_sql_for_test(&[CableEndpointKind::Interface]);
        assert!(
            interface_sql.contains("COALESCE(NULLIF(e.label, ''), e.name)::text AS endpoint_label"),
            "label-bearing endpoint SQL should coalesce label and name: {interface_sql}"
        );

        let power_feed_sql = endpoint_union_sql_for_test(&[CableEndpointKind::PowerFeed]);
        assert!(
            power_feed_sql.contains("FROM dcim_powerfeed e"),
            "power feed SQL should select from dcim_powerfeed: {power_feed_sql}"
        );
        assert!(
            power_feed_sql.contains("e.name::text AS endpoint_label"),
            "power feed SQL should use e.name directly: {power_feed_sql}"
        );
        assert!(
            !power_feed_sql.contains(" e.label") && !power_feed_sql.contains("(e.label"),
            "power feed SQL must not reference missing e.label column: {power_feed_sql}"
        );

        let circuit_sql = endpoint_union_sql_for_test(&[CableEndpointKind::CircuitTermination]);
        assert!(
            circuit_sql.contains("FROM circuits_circuittermination e"),
            "circuit termination SQL should select from circuits_circuittermination: {circuit_sql}"
        );
        assert!(
            circuit_sql.contains("('Termination ' || e.term_side)::text AS endpoint_label"),
            "circuit termination SQL should derive a safe label from term_side: {circuit_sql}"
        );
        assert!(
            !circuit_sql.contains(" e.label") && !circuit_sql.contains("(e.label"),
            "circuit termination SQL must not reference missing e.label column: {circuit_sql}"
        );
    }
}
