use uuid::Uuid;

use crate::access_control::domain::VisibilityPredicate;
use crate::inventory::application::{InventoryMutationAuthorizer, IpamService};

use super::super::list_query::{CustomFieldListFilter, SortSpec};
use crate::errors::AppError;
use crate::inventory::domain::{
    Cluster, ClusterGroup, ClusterListView, ClusterType, Device, DeviceListView, DeviceRole,
    DeviceType, DeviceTypeListView, Manufacturer, Region, RegionListView, Site, SiteGroup,
    SiteListView, Tenant, TenantGroup, TenantListView, VirtualMachine, VirtualMachineListView,
};

#[derive(Debug, Clone)]
pub struct TenantReadScope {
    pub rows: VisibilityPredicate,
    pub groups: VisibilityPredicate,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait TenantRepository: Send + Sync {
    async fn get_by_id(&self, tenant_id: Uuid) -> Result<Option<Tenant>, AppError>;
    async fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<Vec<Tenant>, AppError>;
    /// Row and parent-label visibility are applied before count, sorting and
    /// pagination. `search` is a pre-formatted `%term%` pattern.
    async fn list_hydrated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        search: Option<&str>,
        group_id: &[Uuid],
        sort: Option<SortSpec>,
        scope: &TenantReadScope,
    ) -> Result<(Vec<TenantListView>, i64), AppError>;
    async fn create(
        &self,
        tenant: &Tenant,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
    async fn update(
        &self,
        tenant: &Tenant,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
    async fn delete(
        &self,
        tenant_id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait TenantGroupRepository: Send + Sync {
    async fn get_by_id(&self, tenant_group_id: Uuid) -> Result<Option<TenantGroup>, AppError>;
    async fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        search: Option<&str>,
        parent_id: &[Uuid],
        sort: Option<SortSpec>,
        visibility: &VisibilityPredicate,
    ) -> Result<(Vec<TenantGroup>, i64), AppError>;
    async fn create(
        &self,
        tenant_group: &TenantGroup,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
    async fn update(
        &self,
        tenant_group: &TenantGroup,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
    async fn delete(
        &self,
        tenant_group_id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait SiteRepository: Send + Sync {
    async fn get_by_id(&self, site_id: Uuid) -> Result<Option<Site>, AppError>;
    async fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<Vec<Site>, AppError>;
    async fn list_hydrated(
        &self,
        filter: SiteFilter,
        limit: Option<u32>,
        offset: Option<u32>,
        search: Option<&str>,
    ) -> Result<(Vec<SiteListView>, i64), AppError>;
    async fn create(
        &self,
        site: &Site,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
    async fn update(
        &self,
        site: &Site,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
    async fn delete(
        &self,
        site_id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

/// Site list filter. Multi-value FK fields are `Vec<Uuid>` where an empty vector
/// means "no filter" and a non-empty vector emits `col IN (…)`. `status` is a
/// multi-value string filter. `sort` carries an already-allowlist-validated
/// [`SortSpec`].
#[derive(Debug, Clone, Default)]
pub struct SiteFilter {
    pub visibility: Option<crate::access_control::domain::VisibilityPredicate>,
    pub ids: Option<Vec<Uuid>>,
    pub region_id: Vec<Uuid>,
    pub tenant_id: Vec<Uuid>,
    pub site_group_id: Vec<Uuid>,
    pub site_type_id: Vec<Uuid>,
    pub status: Vec<String>,
    pub custom_fields: CustomFieldListFilter,
    pub ordering: Option<crate::shared::list_query::ListOrdering>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait SiteGroupRepository: Send + Sync {
    async fn get_by_id(&self, group_id: Uuid) -> Result<Option<SiteGroup>, AppError>;
    async fn list_paginated(
        &self,
        filter: SiteGroupFilter,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<(Vec<SiteGroup>, i64), AppError>;
    async fn create(
        &self,
        group: &SiteGroup,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
    async fn update(
        &self,
        group: &SiteGroup,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<SiteGroup, AppError>;
    async fn delete(
        &self,
        group_id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

/// Site-group list filter. Page and count share the same predicate.
#[derive(Debug, Clone, Default)]
pub struct SiteGroupFilter {
    pub visibility: Option<crate::access_control::domain::VisibilityPredicate>,
    pub parent_id: Vec<Uuid>,
    pub search: Option<String>,
    pub sort: Option<crate::shared::list_query::SortSpec>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait ClusterRepository: Send + Sync {
    /// The one cluster read. `visibility` is the caller's typed Inventory row
    /// predicate; an internal metadata caller that deliberately reads without a
    /// request scope passes `None` at its own known boundary.
    async fn get_by_id(
        &self,
        cluster_id: Uuid,
        visibility: Option<&crate::access_control::domain::VisibilityPredicate>,
    ) -> Result<Option<Cluster>, AppError>;
    async fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<(Vec<Cluster>, i64), AppError>;
    /// Canonical hydrated list for the REST envelope. LEFT JOINs resolve the
    /// cluster type / group / site / tenant names so the UI does not need a
    /// secondary lookup pass.
    async fn list_hydrated(
        &self,
        filter: ClusterFilter,
        limit: Option<u32>,
        offset: Option<u32>,
        search: Option<&str>,
    ) -> Result<(Vec<ClusterListView>, i64), AppError>;
    /// Canonical cluster writers. The caller supplies the request's
    /// `InventoryMutationAuthorizer`; no writer path bypasses it and no
    /// `*_authorized` alternate exists.
    async fn create(
        &self,
        cluster: &Cluster,
        inputs: Vec<crate::secrets::application::ApplySecretFieldIntentInput>,
        authorize: &mut dyn crate::inventory::application::InventoryMutationAuthorizer,
    ) -> Result<Cluster, AppError>;
    async fn update(
        &self,
        cluster: &Cluster,
        inputs: Vec<crate::secrets::application::ApplySecretFieldIntentInput>,
        authorize: &mut dyn crate::inventory::application::InventoryMutationAuthorizer,
    ) -> Result<Cluster, AppError>;
    async fn delete(
        &self,
        cluster_id: Uuid,
        authorize: &mut dyn crate::inventory::application::InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

/// Cluster list filter. Multi-value FK fields are `Vec<Uuid>` where an empty
/// vector means "no filter" and a non-empty vector emits `col IN (…)`.
/// `status` is a multi-value string filter. `sort` carries an
/// already-allowlist-validated [`SortSpec`].
#[derive(Debug, Clone, Default)]
pub struct ClusterFilter {
    pub ids: Option<Vec<Uuid>>,
    pub cluster_type_id: Vec<Uuid>,
    pub cluster_group_id: Vec<Uuid>,
    pub site_id: Vec<Uuid>,
    pub tenant_id: Vec<Uuid>,
    pub status: Vec<String>,
    pub custom_fields: CustomFieldListFilter,
    pub sort: Option<SortSpec>,
    /// The caller's typed Inventory row predicate. `None` means the request is
    /// unrestricted; `Some(Never)` hides every row without erroring.
    pub visibility: Option<crate::access_control::domain::VisibilityPredicate>,
    /// Per-label row scopes. A hidden label is withheld from the projection but
    /// never hides the cluster row itself.
    pub labels: ClusterLabelVisibility,
}

/// Label scopes of one cluster read, keyed by the referenced type's canonical
/// Inventory predicate. `None` keeps that label visible to every admitted row.
#[derive(Debug, Clone, Default)]
pub struct ClusterLabelVisibility {
    pub site: Option<crate::access_control::domain::VisibilityPredicate>,
    pub tenant: Option<crate::access_control::domain::VisibilityPredicate>,
    pub cluster_type: Option<crate::access_control::domain::VisibilityPredicate>,
    pub cluster_group: Option<crate::access_control::domain::VisibilityPredicate>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait DeviceRoleRepository: Send + Sync {
    /// The one device-role read. `visibility` is the caller's typed Inventory
    /// row predicate; an internal metadata-only caller passes `None`
    /// deliberately at its own known boundary.
    async fn get_by_id(
        &self,
        role_id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<DeviceRole>, AppError>;
    async fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        search: Option<&str>,
        vm_role: &[String],
        ordering: Option<crate::shared::list_query::ListOrdering>,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(Vec<DeviceRole>, i64), AppError>;
    /// The canonical create. The stored row is returned so the response is what
    /// was persisted; the request's authorizer decides the candidate.
    async fn create(
        &self,
        role: &DeviceRole,
        inputs: Vec<crate::secrets::application::ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<DeviceRole, AppError>;
    /// The canonical update: the writer locks the stored row, applies these
    /// changes to it and decides the stored original and the effective row.
    async fn update(
        &self,
        role_id: Uuid,
        changes: &DeviceRoleChanges,
        inputs: Vec<crate::secrets::application::ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<DeviceRole, AppError>;
    /// The canonical guarded delete; the locked preimage is returned because the
    /// route prunes playbook target-set selectors by the deleted role's name.
    async fn delete(
        &self,
        role_id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<DeviceRole, AppError>;
}

/// The device-role fields the REST payload owns. Anything absent here —
/// `tags`, `config_template_id`, `external_id`, `piping_synced_at` — is
/// metadata of another owner and is carried over from the locked stored row.
#[derive(Debug, Clone, Default)]
pub struct DeviceRoleChanges {
    pub name: Option<String>,
    pub slug: Option<String>,
    pub color: Option<String>,
    pub vm_role: Option<bool>,
    pub description: Option<String>,
    pub custom_fields: Option<serde_json::Value>,
    /// The stored custom-field map `custom_fields` was validated and merged
    /// against. The canonical custom-field service validates outside a
    /// transaction, so the writer compares this base with the map it locks and
    /// refuses the update when a concurrent writer already changed it — the new
    /// value and its secret references are never overwritten by a stale merge.
    pub custom_fields_base: Option<serde_json::Value>,
}

impl DeviceRoleChanges {
    /// The row this request would persist: an omitted field keeps the stored
    /// value and absent metadata is copied from the locked preimage.
    #[must_use]
    pub fn apply_to(&self, original: &DeviceRole) -> DeviceRole {
        DeviceRole {
            id: original.id,
            external_id: original.external_id,
            name: self.name.clone().unwrap_or_else(|| original.name.clone()),
            slug: self.slug.clone().or_else(|| original.slug.clone()),
            color: self.color.clone().or_else(|| original.color.clone()),
            vm_role: self.vm_role.or(original.vm_role),
            description: self
                .description
                .clone()
                .or_else(|| original.description.clone()),
            config_template_id: original.config_template_id,
            tags: original.tags.clone(),
            custom_fields: self
                .custom_fields
                .clone()
                .or_else(|| original.custom_fields.clone()),
            piping_synced_at: original.piping_synced_at,
        }
    }
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait DeviceRepository: Send + Sync {
    async fn get_by_id(&self, device_id: Uuid) -> Result<Option<Device>, AppError>;
    async fn list_paginated(
        &self,
        filter: DeviceFilter,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<Vec<Device>, AppError>;
    async fn list_paginated_projected(
        &self,
        filter: DeviceFilter,
        projection: DeviceListProjection,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<Vec<Device>, AppError> {
        let _ = projection;
        self.list_paginated(filter, limit, offset).await
    }
    async fn list_hydrated(
        &self,
        filter: DeviceFilter,
        limit: Option<u32>,
        offset: Option<u32>,
        search: Option<&str>,
    ) -> Result<(Vec<DeviceListView>, i64), AppError>;
    async fn create(
        &self,
        device: &Device,
        primary_ip: Option<&str>,
        ipam: &IpamService,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<Uuid>, AppError>;
    async fn update(
        &self,
        device: &Device,
        primary_ip: Option<&str>,
        ipam: &IpamService,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<Uuid>, AppError>;
    async fn delete(
        &self,
        device_id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

/// Device list filter. Multi-value FK fields are `Vec<Uuid>` where an empty
/// vector means "no filter" and a non-empty vector emits `col IN (…)`.
/// `region_id` stays single-valued (subquery filter). `sort` carries an
/// already-allowlist-validated [`SortSpec`].
#[derive(Debug, Clone, Default)]
pub struct DeviceFilter {
    pub ids: Option<Vec<Uuid>>,
    pub tenant_id: Vec<Uuid>,
    pub site_id: Vec<Uuid>,
    pub region_id: Option<Uuid>,
    pub role_id: Vec<Uuid>,
    pub device_type_id: Vec<Uuid>,
    pub platform_id: Vec<Uuid>,
    pub cluster_id: Vec<Uuid>,
    pub rack_id: Vec<Uuid>,
    pub location_id: Vec<Uuid>,
    pub status: Vec<String>,
    pub custom_fields: CustomFieldListFilter,
    pub ordering: Option<crate::shared::list_query::ListOrdering>,
    /// Inventory Read predicate for CF projection, filtering and ordering.
    /// Missing authority denies CF access, independently of row visibility.
    pub custom_field_visibility: Option<VisibilityPredicate>,
    /// Row-level connection-target visibility predicate, set by the
    /// REST list handler from the caller's `Read × CONNECTION_TARGET` policies.
    /// `None` = no row filtering. Applied by `list_hydrated` only (the human-
    /// facing REST list); internal/system list paths are unfiltered.
    pub visibility: Option<VisibilityPredicate>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DeviceListProjection {
    pub include_status: bool,
    pub include_primary_ip4_id: bool,
    pub include_primary_ip6_id: bool,
}

impl DeviceListProjection {
    pub fn include_primary_ip(self) -> bool {
        self.include_primary_ip4_id || self.include_primary_ip6_id
    }
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait VirtualMachineRepository: Send + Sync {
    async fn get_by_id(&self, vm_id: Uuid) -> Result<Option<VirtualMachine>, AppError>;
    async fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<Vec<VirtualMachine>, AppError>;
    async fn list_paginated_projected(
        &self,
        projection: VirtualMachineListProjection,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<Vec<VirtualMachine>, AppError> {
        let _ = projection;
        self.list_paginated(limit, offset).await
    }
    async fn list_hydrated(
        &self,
        filter: VirtualMachineFilter,
        limit: Option<u32>,
        offset: Option<u32>,
        search: Option<&str>,
    ) -> Result<(Vec<VirtualMachineListView>, i64), AppError>;
    async fn create(
        &self,
        vm: &VirtualMachine,
        primary_ip: Option<&str>,
        ipam: &IpamService,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<Uuid>, AppError>;
    async fn update(
        &self,
        vm: &VirtualMachine,
        primary_ip: Option<&str>,
        ipam: &IpamService,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<Uuid>, AppError>;
    async fn delete(
        &self,
        vm_id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

/// Virtual-machine list filter. Multi-value FK fields are `Vec<Uuid>` where an
/// empty vector means "no filter" and a non-empty vector emits `col IN (…)`.
/// `status` is a multi-value string filter. `sort` carries an
/// already-allowlist-validated [`SortSpec`].
#[derive(Debug, Clone, Default)]
pub struct VirtualMachineFilter {
    pub ids: Option<Vec<Uuid>>,
    pub cluster_id: Vec<Uuid>,
    pub site_id: Vec<Uuid>,
    pub tenant_id: Vec<Uuid>,
    pub role_id: Vec<Uuid>,
    pub platform_id: Vec<Uuid>,
    pub virtual_machine_type_id: Vec<Uuid>,
    pub status: Vec<String>,
    pub ordering: Option<crate::shared::list_query::ListOrdering>,
    /// Inventory Read predicate for CF ordering; missing authority denies access.
    pub custom_field_visibility: Option<VisibilityPredicate>,
    /// Row-level connection-target visibility predicate; see
    /// [`DeviceFilter::visibility`].
    pub visibility: Option<VisibilityPredicate>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct VirtualMachineListProjection {
    pub include_status: bool,
    pub include_primary_ip4_id: bool,
    pub include_primary_ip6_id: bool,
}

impl VirtualMachineListProjection {
    pub fn include_primary_ip(self) -> bool {
        self.include_primary_ip4_id || self.include_primary_ip6_id
    }
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait RegionRepository: Send + Sync {
    async fn get_by_id(&self, region_id: Uuid) -> Result<Option<Region>, AppError>;
    async fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<Vec<Region>, AppError>;
    async fn list_hydrated(
        &self,
        filter: RegionFilter,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<(Vec<RegionListView>, i64), AppError>;
    async fn create(
        &self,
        region: &Region,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
    async fn update(
        &self,
        region: &Region,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
    async fn delete(
        &self,
        region_id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

/// Region list filter. The page and its count share this filter, including the
/// compiled typed read predicate, so an empty page never falls back to a global
/// count.
#[derive(Debug, Clone, Default)]
pub struct RegionFilter {
    pub visibility: Option<crate::access_control::domain::VisibilityPredicate>,
    pub parent_id: Vec<Uuid>,
    pub search: Option<String>,
    pub sort: Option<crate::shared::list_query::SortSpec>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait ManufacturerRepository: Send + Sync {
    /// The one manufacturer read. `visibility` is the caller's typed Inventory
    /// row predicate; an internal metadata caller passes `None` deliberately.
    async fn get_by_id(
        &self,
        manufacturer_id: Uuid,
        visibility: Option<&crate::access_control::domain::VisibilityPredicate>,
    ) -> Result<Option<Manufacturer>, AppError>;
    async fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        search: Option<&str>,
        sort: Option<SortSpec>,
        visibility: Option<&crate::access_control::domain::VisibilityPredicate>,
    ) -> Result<(Vec<Manufacturer>, i64), AppError>;
    /// Canonical manufacturer writers: the request's authorizer decides the
    /// exact candidate (create/update) or the stored row (delete), and the
    /// stored row is returned so the response is what was persisted.
    async fn create(
        &self,
        manufacturer: &Manufacturer,
        inputs: Vec<crate::secrets::application::ApplySecretFieldIntentInput>,
        authorize: &mut dyn crate::inventory::application::InventoryMutationAuthorizer,
    ) -> Result<Manufacturer, AppError>;
    async fn update(
        &self,
        manufacturer: &Manufacturer,
        inputs: Vec<crate::secrets::application::ApplySecretFieldIntentInput>,
        authorize: &mut dyn crate::inventory::application::InventoryMutationAuthorizer,
    ) -> Result<Manufacturer, AppError>;
    async fn delete(
        &self,
        manufacturer_id: Uuid,
        authorize: &mut dyn crate::inventory::application::InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

/// The typed scopes of one device-type read.
///
/// A device type renders its own row, a hydrated manufacturer label and two
/// derived counts of attached cooling templates. Each is a different public
/// inventory class, so each carries its own canonical predicate instead of
/// borrowing the device-type row scope. `None` is the exact unscoped scope: it
/// is only for internal metadata callers that render neither the row nor a
/// count to a caller without the matching authority, and it keeps the previous
/// whole-table meaning of a count.
#[derive(Debug, Clone, Default)]
pub struct DeviceTypeReadScope {
    /// The `dcim.devicetype` row predicate of this read.
    pub rows: Option<VisibilityPredicate>,
    /// The `dcim.manufacturer` predicate of the hydrated label. A hidden label
    /// renders `null`; the device-type row and its structural id stay.
    pub manufacturer_label: Option<VisibilityPredicate>,
    /// The `dcim.coolingintaketemplate` predicate of the intake count.
    pub intake_templates: Option<VisibilityPredicate>,
    /// The `dcim.coolingoutflowtemplate` predicate of the outflow count.
    pub outflow_templates: Option<VisibilityPredicate>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait DeviceTypeRepository: Send + Sync {
    /// The one device-type read. `scope.rows` filters the row, and the two
    /// counts are filtered by their own child scopes.
    async fn get_by_id(
        &self,
        device_type_id: Uuid,
        scope: &DeviceTypeReadScope,
    ) -> Result<Option<DeviceType>, AppError>;
    /// The unfiltered-shape collection read with the same row scope, search and
    /// manufacturer filter as the hydrated list. It carries no manufacturer
    /// label, so no label scope applies.
    async fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        search: Option<&str>,
        manufacturer_id: &[Uuid],
        scope: &DeviceTypeReadScope,
    ) -> Result<(Vec<DeviceType>, i64), AppError>;
    /// Canonical hydrated list for the REST envelope. A LEFT JOIN resolves the
    /// manufacturer name so the UI does not need a secondary lookup pass; the
    /// label is scoped by `scope.manufacturer_label` and so is its sort key.
    async fn list_hydrated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        search: Option<&str>,
        manufacturer_id: &[Uuid],
        ordering: Option<crate::shared::list_query::ListOrdering>,
        scope: &DeviceTypeReadScope,
    ) -> Result<(Vec<DeviceTypeListView>, i64), AppError>;
    /// The canonical create. The request's authorizer decides the candidate and
    /// the actually attached manufacturer, and the stored row is returned
    /// because the response is what was persisted. `scope` supplies only the
    /// caller's child-class count predicates of that stored row.
    async fn create(
        &self,
        device_type: &DeviceType,
        inputs: Vec<crate::secrets::application::ApplySecretFieldIntentInput>,
        scope: &DeviceTypeReadScope,
        authorize: &mut dyn crate::inventory::application::InventoryMutationAuthorizer,
    ) -> Result<DeviceType, AppError>;
    /// The canonical update: the writer locks the stored row, applies these
    /// changes to it and decides the stored original and the effective row.
    async fn update(
        &self,
        device_type_id: Uuid,
        changes: &DeviceTypeChanges,
        inputs: Vec<crate::secrets::application::ApplySecretFieldIntentInput>,
        scope: &DeviceTypeReadScope,
        authorize: &mut dyn crate::inventory::application::InventoryMutationAuthorizer,
    ) -> Result<DeviceType, AppError>;
    /// The canonical guarded delete; the route answers 204 and renders no row.
    async fn delete(
        &self,
        device_type_id: Uuid,
        authorize: &mut dyn crate::inventory::application::InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

/// The device-type fields the REST payload owns. Anything absent here —
/// `default_platform_id`, `part_number`, `u_height`, `is_full_depth`,
/// `subdevice_role`, `airflow`, `weight`, `weight_unit`, both images, `tags`,
/// `external_id` and `piping_synced_at` — is metadata of another owner and is
/// carried over from the locked stored row, never from a route snapshot.
#[derive(Debug, Clone)]
pub struct DeviceTypeChanges {
    pub manufacturer_id: Uuid,
    pub model: String,
    pub slug: String,
    /// Nested payload semantics: `None` keeps the stored value, `Some(None)`
    /// clears it, `Some(Some(..))` sets it.
    pub cooling_method: Option<Option<String>>,
    pub end_of_life: Option<Option<chrono::NaiveDate>>,
    /// The payload is a full PUT of these columns, so an omitted description or
    /// comment clears the stored value exactly as it did before.
    pub description: Option<String>,
    pub comments: Option<String>,
    /// Present only when the payload carried custom fields: an absent payload
    /// means no custom-field write at all.
    pub custom_fields: Option<serde_json::Value>,
    /// The stored custom-field map the payload was validated and merged against.
    /// The canonical custom-field service validates outside a transaction, so
    /// the writer compares this base with the map it locks and refuses the
    /// update when a concurrent writer already changed it — the newer value and
    /// its secret references are never overwritten by a stale merge.
    pub custom_fields_base: Option<serde_json::Value>,
}

impl DeviceTypeChanges {
    /// The row this request would persist: the payload columns are replaced and
    /// every other column comes from the locked preimage.
    #[must_use]
    pub fn apply_to(&self, original: &DeviceType) -> DeviceType {
        DeviceType {
            id: original.id,
            external_id: original.external_id,
            manufacturer_id: self.manufacturer_id,
            model: self.model.clone(),
            slug: self.slug.clone(),
            default_platform_id: original.default_platform_id,
            part_number: original.part_number.clone(),
            u_height: original.u_height,
            is_full_depth: original.is_full_depth,
            subdevice_role: original.subdevice_role.clone(),
            airflow: original.airflow.clone(),
            cooling_method: self
                .cooling_method
                .clone()
                .unwrap_or_else(|| original.cooling_method.clone()),
            end_of_life: self.end_of_life.unwrap_or(original.end_of_life),
            cooling_intake_template_count: original.cooling_intake_template_count,
            cooling_outflow_template_count: original.cooling_outflow_template_count,
            weight: original.weight,
            weight_unit: original.weight_unit.clone(),
            front_image: original.front_image.clone(),
            rear_image: original.rear_image.clone(),
            description: self.description.clone(),
            comments: self.comments.clone(),
            tags: original.tags.clone(),
            custom_fields: self
                .custom_fields
                .clone()
                .or_else(|| original.custom_fields.clone()),
            piping_synced_at: original.piping_synced_at,
        }
    }
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait ClusterTypeRepository: Send + Sync {
    /// The one cluster-type read. `visibility` is the caller's typed Inventory
    /// row predicate; an internal metadata caller passes `None` deliberately.
    async fn get_by_id(
        &self,
        cluster_type_id: Uuid,
        visibility: Option<&crate::access_control::domain::VisibilityPredicate>,
    ) -> Result<Option<ClusterType>, AppError>;
    async fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        search: Option<&str>,
        sort: Option<SortSpec>,
        visibility: Option<&crate::access_control::domain::VisibilityPredicate>,
    ) -> Result<(Vec<ClusterType>, i64), AppError>;
    /// Canonical cluster-type writers: the request's authorizer decides the
    /// exact candidate (create/update) or the stored row (delete), and the
    /// stored row is returned so the response is what was persisted.
    async fn create(
        &self,
        cluster_type: &ClusterType,
        inputs: Vec<crate::secrets::application::ApplySecretFieldIntentInput>,
        authorize: &mut dyn crate::inventory::application::InventoryMutationAuthorizer,
    ) -> Result<ClusterType, AppError>;
    async fn update(
        &self,
        cluster_type: &ClusterType,
        inputs: Vec<crate::secrets::application::ApplySecretFieldIntentInput>,
        authorize: &mut dyn crate::inventory::application::InventoryMutationAuthorizer,
    ) -> Result<ClusterType, AppError>;
    async fn delete(
        &self,
        cluster_type_id: Uuid,
        authorize: &mut dyn crate::inventory::application::InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait ClusterGroupRepository: Send + Sync {
    /// The one cluster-group read. `visibility` is the caller's typed Inventory
    /// row predicate; an internal metadata caller passes `None` deliberately.
    async fn get_by_id(
        &self,
        cluster_group_id: Uuid,
        visibility: Option<&crate::access_control::domain::VisibilityPredicate>,
    ) -> Result<Option<ClusterGroup>, AppError>;
    async fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        search: Option<&str>,
        sort: Option<SortSpec>,
        visibility: Option<&crate::access_control::domain::VisibilityPredicate>,
    ) -> Result<(Vec<ClusterGroup>, i64), AppError>;
    /// Canonical cluster-group writers: the request's authorizer decides the
    /// candidate (create/update) or the stored row (delete); the stored row is
    /// returned so the response is what was persisted.
    async fn create(
        &self,
        cluster_group: &ClusterGroup,
        inputs: Vec<crate::secrets::application::ApplySecretFieldIntentInput>,
        authorize: &mut dyn crate::inventory::application::InventoryMutationAuthorizer,
    ) -> Result<ClusterGroup, AppError>;
    async fn update(
        &self,
        cluster_group: &ClusterGroup,
        inputs: Vec<crate::secrets::application::ApplySecretFieldIntentInput>,
        authorize: &mut dyn crate::inventory::application::InventoryMutationAuthorizer,
    ) -> Result<ClusterGroup, AppError>;
    async fn delete(
        &self,
        cluster_group_id: Uuid,
        authorize: &mut dyn crate::inventory::application::InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}
