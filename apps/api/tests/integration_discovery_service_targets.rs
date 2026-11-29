//! PIP-425 second unit: `ipam.service` candidates and their visibility in the
//! inventory discovery read model.
//!
//! The discovery CTE has a `service_targets` arm, but no consumer may see it
//! yet: the default read stays host-only, and only an explicit `kinds` request
//! reaches service rows. A service row carries its own identity, tags and
//! description plus the scope facts of the object it is declared on, and
//! `DiscoveryHostRow::service` holds the parent identity so no consumer can
//! mistake the service id for a host id.
//!
//! Two properties are load-bearing here:
//!
//! - a service with no usable address (no bound service IP and no parent IP)
//!   stays a CANDIDATE with an empty `host_address` and no `address_source`, so
//!   coverage can explain it later; the render path, not this read model,
//!   decides that it is not a target;
//! - a dangling parent is excluded, because a service row may never invent a
//!   parent, a facet, or (above all) an address.
//!
//! The visibility half proves the composed predicate: the service object leg
//! and the parent leg (typed by the parent's canonical kind) are applied in the
//! same WHERE clause, before `LIMIT`/`OFFSET`, so a hidden row consumes no page
//! slot; a NULL parent facet never satisfies a facet comparison; and an
//! id-keyed batch read never admits a service id as if it were a host id.
//!
//! These are read-model assertions only: no emitted scrape target, port or
//! render policy is asserted, because a later unit owns that.
//!
//! The suite creates its own migrated database, so it needs the Postgres server
//! and nothing else (no pre-seeded schema, no Redis).

mod common;

use std::collections::HashMap;

use piping_inventory_domain::access_control::domain::{
    Action, Facet, Policy, PolicyEffect, ResourceType, VisibilityPredicate,
    compile_typed_inventory_visibility,
};
use piping_inventory_domain::inventory::domain::{
    DiscoveryHostFilters, DiscoveryHostRow, DiscoveryIpAddressParentVisibility,
    DiscoveryServiceParentVisibility, DiscoveryVisibility,
};
use piping_inventory_domain::inventory::infrastructure::persistence::{
    DiscoveryRepository, SqlxDiscoveryRepository,
};
use serde_json::{Value, json};
use sqlx::migrate::MigrateDatabase;
use sqlx::{PgPool, Postgres};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Every facet the discovery read model can compare (`DISCOVERY_*_VISIBILITY_COLUMNS`),
/// so a compiled typed projection supplies no extra JSON attribute key.
const ALL_FACETS: [Facet; 7] = [
    Facet::RoleId,
    Facet::SiteId,
    Facet::RegionId,
    Facet::TenantId,
    Facet::PlatformId,
    Facet::ClusterId,
    Facet::Status,
];

const POLICY_CONTEXT: &str = r#"{"ip": "10.1.2.3", "timestamp": "2026-07-13T12:00:00Z"}"#;

// ---------------------------------------------------------------------------
// Disposable schema
// ---------------------------------------------------------------------------

async fn isolated_pool(prefix: &str) -> TestResult<(PgPool, String)> {
    let mut url = url::Url::parse(&common::database_url())?;
    url.set_path(&format!("/{prefix}_{}", Uuid::now_v7().simple()));
    let url = url.to_string();
    <Postgres as MigrateDatabase>::create_database(&url).await?;
    let pool = PgPool::connect(&url).await?;
    sqlx::migrate::Migrator::new(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("migrations")
            .as_path(),
    )
    .await?
    .run(&pool)
    .await?;
    Ok((pool, url))
}

async fn drop_pool(pool: PgPool, url: &str) {
    pool.close().await;
    let _ = <Postgres as MigrateDatabase>::force_drop_database(url).await;
}

// ---------------------------------------------------------------------------
// Fixture helpers
// ---------------------------------------------------------------------------

async fn content_type(pool: &PgPool, app_label: &str, model: &str) -> TestResult<Uuid> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = $1 AND model = $2",
    )
    .bind(app_label)
    .bind(model)
    .fetch_one(pool)
    .await?)
}

async fn insert_tenant(pool: &PgPool, name: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO tenancy_tenant (id, custom_field_data, name, slug, description, comments) \
         VALUES ($1, '{}'::jsonb, $2, $2, '', '')",
    )
    .bind(id)
    .bind(name)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn insert_ip(pool: &PgPool, address: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO ipam_ipaddress (id, custom_field_data, address, status, dns_name, description, comments) \
         VALUES ($1, '{}'::jsonb, $2::inet, 'active', '', '', '')",
    )
    .bind(id)
    .bind(address)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn insert_service(
    pool: &PgPool,
    name: &str,
    description: &str,
    parent_type_id: Uuid,
    parent_id: Uuid,
    tags: &[String],
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO ipam_service (id, custom_field_data, name, description, comments, \
         parent_object_id, parent_object_type_id, port_mappings, tags) \
         VALUES ($1, '{}'::jsonb, $2, $3, '', $4, $5, $6, $7)",
    )
    .bind(id)
    .bind(name)
    .bind(description)
    .bind(parent_id)
    .bind(parent_type_id)
    .bind(vec!["tcp/9100".to_string()])
    .bind(tags.to_vec())
    .execute(pool)
    .await?;
    Ok(id)
}

async fn bind_ip(pool: &PgPool, service_id: Uuid, ip_id: Uuid) -> TestResult {
    sqlx::query("INSERT INTO ipam_service_ipaddresses (service_id, ipaddress_id) VALUES ($1, $2)")
        .bind(service_id)
        .bind(ip_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// One virtual machine with an own site and tenant — the parent kind whose
/// visibility leg and tenant facet must behave like a device's.
async fn insert_vm(
    pool: &PgPool,
    name: &str,
    site_id: Uuid,
    tenant_id: Option<Uuid>,
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO virtualization_virtualmachine (custom_field_data, id, name, status, \
         comments, description, interface_count, virtual_disk_count, serial, start_on_boot, \
         site_id, cluster_id, tenant_id) \
         VALUES ('{}', $1, $2, 'active', '', '', 0, 0, '', 'inherit', $3, NULL, $4)",
    )
    .bind(id)
    .bind(name)
    .bind(site_id)
    .bind(tenant_id)
    .execute(pool)
    .await?;
    Ok(id)
}

/// The parent identity a service row must expose, kept apart from the row's own
/// `host_id` on purpose.
struct Parent {
    id: Uuid,
    name: String,
    kind: &'static str,
}

struct Fixtures {
    prefix: String,
    /// Device carrying the scope facts the service rows inherit.
    device_id: Uuid,
    device_name: String,
    device_site_id: Uuid,
    device_site_name: String,
    device_role_name: String,
    /// Device with no primary IP at all.
    bare_device_id: Uuid,
    bare_device_name: String,
    /// Device in another tenant: the row a parent-tenant predicate must hide.
    other_tenant_device_id: Uuid,
    vm_id: Uuid,
    vm_name: String,
    tenant_a: Uuid,
    service_bound_id: Uuid,
    service_parent_ip_id: Uuid,
    service_addressless_id: Uuid,
    service_fhrp_id: Uuid,
    service_other_tenant_id: Uuid,
    service_vm_id: Uuid,
    service_dangling_id: Uuid,
    fhrp_id: Uuid,
    fhrp_name: String,
    tag_id: String,
}

impl Fixtures {
    fn host_ids(&self) -> Vec<Uuid> {
        vec![
            self.device_id,
            self.bare_device_id,
            self.other_tenant_device_id,
            self.vm_id,
        ]
    }

    fn service_ids(&self) -> Vec<Uuid> {
        vec![
            self.service_bound_id,
            self.service_parent_ip_id,
            self.service_addressless_id,
            self.service_fhrp_id,
            self.service_other_tenant_id,
            self.service_vm_id,
        ]
    }
}

async fn insert_fixtures(pool: &PgPool) -> TestResult<Fixtures> {
    let prefix = format!("pip425disc-{}", Uuid::now_v7().simple());
    let (device_id, device_name) = common::seed_device(pool, &prefix).await?;
    let (bare_device_id, bare_device_name) = common::seed_device(pool, &prefix).await?;
    let (other_tenant_device_id, _) = common::seed_device(pool, &prefix).await?;

    let tenant_a = insert_tenant(pool, &format!("{prefix}-tenant-a")).await?;
    let tenant_b = insert_tenant(pool, &format!("{prefix}-tenant-b")).await?;

    let primary_ip = insert_ip(pool, "192.0.2.200/24").await?;
    sqlx::query("UPDATE dcim_device SET primary_ip4_id = $2, tenant_id = $3 WHERE id = $1")
        .bind(device_id)
        .bind(primary_ip)
        .bind(tenant_a)
        .execute(pool)
        .await?;
    sqlx::query("UPDATE dcim_device SET tenant_id = $2 WHERE id = $1")
        .bind(other_tenant_device_id)
        .bind(tenant_b)
        .execute(pool)
        .await?;

    let device_site: (Uuid, String) = sqlx::query_as(
        "SELECT s.id, s.name FROM dcim_site s JOIN dcim_device d ON d.site_id = s.id WHERE d.id = $1",
    )
    .bind(device_id)
    .fetch_one(pool)
    .await?;
    let device_role_name: String = sqlx::query_scalar(
        "SELECT r.name FROM dcim_devicerole r JOIN dcim_device d ON d.role_id = r.id WHERE d.id = $1",
    )
    .bind(device_id)
    .fetch_one(pool)
    .await?;

    let vm_name = format!("{prefix}-vm");
    let vm_id = insert_vm(pool, &vm_name, device_site.0, Some(tenant_a)).await?;

    let tag_uuid: Uuid =
        sqlx::query_scalar("INSERT INTO inventory_tag (name, slug) VALUES ($1, $1) RETURNING id")
            .bind(format!("{prefix}-svc-tag"))
            .fetch_one(pool)
            .await?;
    let tag_id = tag_uuid.to_string();

    let device_type = content_type(pool, "dcim", "device").await?;
    let vm_type = content_type(pool, "virtualization", "virtualmachine").await?;
    let fhrp_type = content_type(pool, "ipam", "fhrpgroup").await?;

    let service_bound_id = insert_service(
        pool,
        &format!("{prefix}-svc-bound"),
        "service under test",
        device_type,
        device_id,
        std::slice::from_ref(&tag_id),
    )
    .await?;
    // Inet ordering (192.0.2.9 < 192.0.2.10) differs from text ordering, so the
    // winning address proves the deterministic `ORDER BY ip.address` choice.
    let higher = insert_ip(pool, "192.0.2.10/24").await?;
    let lower = insert_ip(pool, "192.0.2.9/24").await?;
    bind_ip(pool, service_bound_id, higher).await?;
    bind_ip(pool, service_bound_id, lower).await?;

    let service_parent_ip_id = insert_service(
        pool,
        &format!("{prefix}-svc-parent"),
        "inherits the parent address",
        device_type,
        device_id,
        &[],
    )
    .await?;
    let service_addressless_id = insert_service(
        pool,
        &format!("{prefix}-svc-addressless"),
        "no address anywhere",
        device_type,
        bare_device_id,
        &[],
    )
    .await?;
    let service_dangling_id = insert_service(
        pool,
        &format!("{prefix}-svc-dangling"),
        "parent does not exist",
        device_type,
        Uuid::now_v7(),
        &[],
    )
    .await?;

    let fhrp_id = Uuid::now_v7();
    let fhrp_name = format!("{prefix}-fhrp");
    sqlx::query(
        "INSERT INTO ipam_fhrpgroup (id, custom_field_data, group_id, name, protocol, description, comments) \
         VALUES ($1, '{}'::jsonb, 1, $2, 'vrrp', '', '')",
    )
    .bind(fhrp_id)
    .bind(&fhrp_name)
    .execute(pool)
    .await?;
    let service_fhrp_id = insert_service(
        pool,
        &format!("{prefix}-svc-fhrp"),
        "service on an fhrp group",
        fhrp_type,
        fhrp_id,
        &[],
    )
    .await?;
    let fhrp_bound_ip = insert_ip(pool, "198.51.100.7/32").await?;
    bind_ip(pool, service_fhrp_id, fhrp_bound_ip).await?;

    // Sorts between `-svc-fhrp` and `-svc-parent`: the page test needs a hidden
    // candidate in the middle of the visible order.
    let service_other_tenant_id = insert_service(
        pool,
        &format!("{prefix}-svc-iz-tenant"),
        "parent in another tenant",
        device_type,
        other_tenant_device_id,
        &[],
    )
    .await?;
    let other_tenant_ip = insert_ip(pool, "198.51.100.8/32").await?;
    bind_ip(pool, service_other_tenant_id, other_tenant_ip).await?;

    let service_vm_id = insert_service(
        pool,
        &format!("{prefix}-svc-vm"),
        "service on a virtual machine",
        vm_type,
        vm_id,
        &[],
    )
    .await?;
    let vm_ip = insert_ip(pool, "198.51.100.9/32").await?;
    bind_ip(pool, service_vm_id, vm_ip).await?;

    Ok(Fixtures {
        prefix,
        device_id,
        device_name,
        device_site_id: device_site.0,
        device_site_name: device_site.1,
        device_role_name,
        bare_device_id,
        bare_device_name,
        other_tenant_device_id,
        vm_id,
        vm_name,
        tenant_a,
        service_bound_id,
        service_parent_ip_id,
        service_addressless_id,
        service_fhrp_id,
        service_other_tenant_id,
        service_vm_id,
        service_dangling_id,
        fhrp_id,
        fhrp_name,
        tag_id,
    })
}

// ---------------------------------------------------------------------------
// Predicates and filters
// ---------------------------------------------------------------------------

/// A compiled typed `Read × Inventory` projection for one content type, scoped
/// to one tenant. Built through the canonical compiler (with the explicit
/// `object_type` discriminator a stored typed policy carries), not by hand.
fn typed_tenant_visible(object_type: &str, tenant_id: Uuid) -> VisibilityPredicate {
    let policy = Policy {
        id: Uuid::now_v7(),
        name: "inventory read".to_string(),
        description: None,
        effect: PolicyEffect::Allow,
        actions: vec![Action::Read],
        resource_types: vec![ResourceType::Inventory],
        constraints: Some(json!({
            "attributes": {
                "object_type": object_type,
                "tenant_id": tenant_id.to_string(),
            }
        })),
        subjects: Vec::new(),
        resources: vec!["*".to_string()],
        enabled: true,
    };
    let context: Value = serde_json::from_str(POLICY_CONTEXT).expect("policy context");
    compile_typed_inventory_visibility(&[policy], &context, None, object_type, &ALL_FACETS)
        .expect("typed inventory projection compiles")
}

fn visibility(
    hosts: VisibilityPredicate,
    services: VisibilityPredicate,
    device: VisibilityPredicate,
    virtual_machine: VisibilityPredicate,
    fhrp_group: VisibilityPredicate,
) -> DiscoveryVisibility {
    DiscoveryVisibility {
        hosts,
        services,
        service_parents: DiscoveryServiceParentVisibility {
            device,
            virtual_machine,
            fhrp_group,
        },
        // This suite exercises service rows only; IP rows stay unreachable.
        ip_addresses: VisibilityPredicate::Never,
        ip_address_parents: DiscoveryIpAddressParentVisibility::never(),
    }
}

fn filters(
    prefix: &str,
    kinds: Option<Vec<&str>>,
    limit: u32,
    offset: u32,
) -> DiscoveryHostFilters {
    DiscoveryHostFilters {
        search: Some(prefix.to_string()),
        kinds: kinds.map(|kinds| kinds.into_iter().map(str::to_string).collect()),
        fetch_limit: limit,
        fetch_offset: offset,
        ..DiscoveryHostFilters::default()
    }
}

async fn rows(
    repository: &SqlxDiscoveryRepository,
    filters: &DiscoveryHostFilters,
    visibility: Option<&DiscoveryVisibility>,
) -> TestResult<Vec<DiscoveryHostRow>> {
    Ok(repository.list_discovery_hosts(filters, visibility).await?)
}

fn names(rows: &[DiscoveryHostRow]) -> Vec<String> {
    rows.iter().map(|row| row.host_name.clone()).collect()
}

fn sorted_ids(rows: &[DiscoveryHostRow]) -> Vec<Uuid> {
    let mut ids: Vec<Uuid> = rows.iter().map(|row| row.host_id).collect();
    ids.sort_unstable();
    ids
}

fn by_id(rows: &[DiscoveryHostRow]) -> HashMap<Uuid, &DiscoveryHostRow> {
    rows.iter().map(|row| (row.host_id, row)).collect()
}

fn service(prefix: &str, suffix: &str) -> String {
    format!("{prefix}-svc-{suffix}")
}

// ---------------------------------------------------------------------------
// Baseline: the default read is host-only
// ---------------------------------------------------------------------------

async fn assert_default_read_is_host_only(
    repository: &SqlxDiscoveryRepository,
    fixtures: &Fixtures,
) -> TestResult {
    let prefix = fixtures.prefix.as_str();
    let default_rows = rows(repository, &filters(prefix, None, 50, 0), None).await?;
    assert!(
        default_rows.iter().all(|row| row.kind != "service"),
        "the default read must never return a service row"
    );
    assert!(
        default_rows.iter().all(|row| row.service.is_none()),
        "a host row carries no service identity"
    );
    let mut expected = fixtures.host_ids();
    expected.sort_unstable();
    assert_eq!(sorted_ids(&default_rows), expected);

    let pinned = DiscoveryHostFilters {
        search: Some(prefix.to_string()),
        fetch_limit: 50,
        ..DiscoveryHostFilters::host_only()
    };
    let pinned_rows = rows(repository, &pinned, None).await?;
    assert_eq!(sorted_ids(&pinned_rows), expected);

    // The compiled host-only projection (service legs deny) must not change the
    // host surface either.
    let hosts_only = DiscoveryVisibility::hosts_only(VisibilityPredicate::Always);
    let compiled_hosts_only =
        rows(repository, &filters(prefix, None, 50, 0), Some(&hosts_only)).await?;
    assert_eq!(sorted_ids(&compiled_hosts_only), expected);
    Ok(())
}

// ---------------------------------------------------------------------------
// Candidates and their inherited facts
// ---------------------------------------------------------------------------

fn assert_service_identity(row: &DiscoveryHostRow, parent: Parent) {
    let service = row
        .service
        .as_ref()
        .unwrap_or_else(|| panic!("{} must carry a service identity", row.host_name));
    assert_eq!(service.parent.id, parent.id, "parent id");
    assert_eq!(service.parent.name, parent.name, "parent name");
    assert_eq!(service.parent.kind, parent.kind, "parent kind");
    assert_ne!(
        row.host_id, service.parent.id,
        "the row id is the service's own id, never the parent's"
    );
}

async fn assert_service_candidates(
    repository: &SqlxDiscoveryRepository,
    fixtures: &Fixtures,
) -> TestResult {
    let prefix = fixtures.prefix.as_str();
    let service_rows = rows(
        repository,
        &filters(prefix, Some(vec!["service"]), 50, 0),
        None,
    )
    .await?;

    let mut expected = fixtures.service_ids();
    expected.sort_unstable();
    assert_eq!(
        sorted_ids(&service_rows),
        expected,
        "a valid addressless service and an fhrp-group service stay candidates; \
         only the dangling-parent service is dropped"
    );
    assert!(service_rows.iter().all(|row| row.kind == "service"));

    let indexed = by_id(&service_rows);

    // A bound service IP wins, deterministically by inet address.
    let bound = indexed
        .get(&fixtures.service_bound_id)
        .ok_or("bound service row is missing")?;
    assert_service_identity(
        bound,
        Parent {
            id: fixtures.device_id,
            name: fixtures.device_name.clone(),
            kind: "device",
        },
    );
    assert_eq!(bound.host_name, service(prefix, "bound"));
    assert_eq!(bound.host_address, "192.0.2.9");
    assert_eq!(
        bound
            .service
            .as_ref()
            .and_then(|s| s.address_source.as_deref()),
        Some("service_ipaddress")
    );
    assert_eq!(bound.site_id, Some(fixtures.device_site_id));
    assert_eq!(
        bound.site_name.as_deref(),
        Some(fixtures.device_site_name.as_str())
    );
    assert_eq!(
        bound.role_name.as_deref(),
        Some(fixtures.device_role_name.as_str())
    );
    assert_eq!(bound.status.as_deref(), Some("active"));
    assert_eq!(bound.description.as_deref(), Some("service under test"));
    assert_eq!(bound.tags, vec![fixtures.tag_id.clone()]);
    assert_eq!(bound.primary_ip4, None);
    assert!(bound.interface_addresses.is_empty());
    assert!(bound.tunnel_addresses.is_empty());

    // No bound IP: the parent host's primary address, explicitly attributed.
    let inherited = indexed
        .get(&fixtures.service_parent_ip_id)
        .ok_or("parent-address service row is missing")?;
    assert_service_identity(
        inherited,
        Parent {
            id: fixtures.device_id,
            name: fixtures.device_name.clone(),
            kind: "device",
        },
    );
    assert_eq!(inherited.host_address, "192.0.2.200");
    assert_eq!(
        inherited
            .service
            .as_ref()
            .and_then(|s| s.address_source.as_deref()),
        Some("parent_address")
    );
    assert!(inherited.tags.is_empty());

    // Retained candidate without an address: empty address, no source, and no
    // invented one (no name fallback, no UUID, no listener port).
    let addressless = indexed
        .get(&fixtures.service_addressless_id)
        .ok_or("addressless service row is missing")?;
    assert_service_identity(
        addressless,
        Parent {
            id: fixtures.bare_device_id,
            name: fixtures.bare_device_name.clone(),
            kind: "device",
        },
    );
    assert_eq!(addressless.host_address, "");
    assert_eq!(
        addressless
            .service
            .as_ref()
            .and_then(|s| s.address_source.as_deref()),
        None
    );

    // An fhrp-group parent has no primary address of its own; the bound service
    // IP is the whole address fact.
    let fhrp = indexed
        .get(&fixtures.service_fhrp_id)
        .ok_or("fhrp-group service row is missing")?;
    assert_service_identity(
        fhrp,
        Parent {
            id: fixtures.fhrp_id,
            name: fixtures.fhrp_name.clone(),
            kind: "fhrpgroup",
        },
    );
    assert_eq!(fhrp.host_address, "198.51.100.7");
    assert_eq!(
        fhrp.service
            .as_ref()
            .and_then(|s| s.address_source.as_deref()),
        Some("service_ipaddress")
    );
    assert_eq!(fhrp.site_id, None);
    assert_eq!(fhrp.tenant_id, None);
    assert_eq!(fhrp.role_id, None);
    assert_eq!(fhrp.status, None);

    // The VM parent keeps its own identity and kind.
    let vm = indexed
        .get(&fixtures.service_vm_id)
        .ok_or("vm service row is missing")?;
    assert_service_identity(
        vm,
        Parent {
            id: fixtures.vm_id,
            name: fixtures.vm_name.clone(),
            kind: "virtual_machine",
        },
    );
    assert_eq!(vm.tenant_id, Some(fixtures.tenant_a));

    assert!(
        !indexed.contains_key(&fixtures.service_dangling_id),
        "a service whose parent id resolves to no row must be excluded"
    );

    let mixed = rows(
        repository,
        &filters(
            prefix,
            Some(vec!["device", "virtual_machine", "service"]),
            50,
            0,
        ),
        None,
    )
    .await?;
    assert_eq!(mixed.len(), 10);
    assert_eq!(mixed.iter().filter(|row| row.kind == "service").count(), 6);
    assert_eq!(mixed.iter().filter(|row| row.service.is_some()).count(), 6);
    Ok(())
}

/// The SD status allow-lists decide a *host*, so they can only judge a row that
/// carries that facet: a service on an FHRP group has no device status and no
/// site, and must not be dropped as if it belonged to an inactive device.
/// A service whose parent IS a device keeps exactly the parent's outcome.
async fn assert_status_allow_lists_keep_facet_less_parents(
    repository: &SqlxDiscoveryRepository,
    fixtures: &Fixtures,
) -> TestResult {
    let prefix = fixtures.prefix.as_str();
    let all_services = rows(
        repository,
        &filters(prefix, Some(vec!["service"]), 50, 0),
        None,
    )
    .await?;
    let facet_less = all_services
        .iter()
        .filter(|row| {
            row.service
                .as_ref()
                .is_some_and(|service| service.parent.kind == "fhrpgroup")
        })
        .map(|row| row.host_id)
        .collect::<Vec<_>>();
    assert_eq!(
        facet_less,
        vec![fixtures.service_fhrp_id],
        "the fixture has exactly one service on a facet-less parent"
    );

    // No device in the estate has this status, so a host row cannot match it.
    let mut device_status = filters(prefix, Some(vec!["service"]), 50, 0);
    device_status.allowed_statuses = Some(vec!["pip425-no-such-device-status".to_string()]);
    let kept = rows(repository, &device_status, None).await?;
    assert_eq!(
        sorted_ids(&kept),
        facet_less,
        "the device-status allow-list keeps only the service whose parent has no \
         status, and still excludes every service that inherits one"
    );

    let mut site_status = filters(prefix, Some(vec!["service"]), 50, 0);
    site_status.allowed_site_statuses = Some(vec!["pip425-no-such-site-status".to_string()]);
    let kept = rows(repository, &site_status, None).await?;
    assert_eq!(
        sorted_ids(&kept),
        facet_less,
        "the site-status allow-list cannot exclude a service whose parent has no site"
    );

    // An explicit request filter is a deliberate narrowing of the caller's own
    // list, so it stays strict for every row, the facet-less parent included.
    let mut explicit = filters(prefix, Some(vec!["service"]), 50, 0);
    explicit.status = Some("pip425-no-such-device-status".to_string());
    assert!(
        rows(repository, &explicit, None).await?.is_empty(),
        "an explicit `status` request never bypasses the comparison"
    );
    Ok(())
}

/// The excluded service is still an inventory row; only the read model drops it.
async fn assert_dangling_row_survives(pool: &PgPool, fixtures: &Fixtures) -> TestResult {
    let present: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_service WHERE id = $1")
        .bind(fixtures.service_dangling_id)
        .fetch_one(pool)
        .await?;
    assert_eq!(present, 1, "the dangling-parent service still exists");
    Ok(())
}

// ---------------------------------------------------------------------------
// Composed visibility
// ---------------------------------------------------------------------------

async fn assert_service_leg_denies_every_row(
    repository: &SqlxDiscoveryRepository,
    fixtures: &Fixtures,
) -> TestResult {
    let denied = visibility(
        VisibilityPredicate::Always,
        VisibilityPredicate::Never,
        VisibilityPredicate::Always,
        VisibilityPredicate::Always,
        VisibilityPredicate::Always,
    );
    let hidden = rows(
        repository,
        &filters(fixtures.prefix.as_str(), Some(vec!["service"]), 50, 0),
        Some(&denied),
    )
    .await?;
    assert!(
        hidden.is_empty(),
        "a denied service leg admits no service row"
    );

    // Host rows keep their own leg: the denial is per kind, not global.
    let hosts = rows(
        repository,
        &filters(fixtures.prefix.as_str(), None, 50, 0),
        Some(&denied),
    )
    .await?;
    let mut expected = fixtures.host_ids();
    expected.sort_unstable();
    assert_eq!(sorted_ids(&hosts), expected);
    Ok(())
}

async fn assert_parent_legs_deny_by_kind(
    repository: &SqlxDiscoveryRepository,
    fixtures: &Fixtures,
) -> TestResult {
    let prefix = fixtures.prefix.as_str();

    let device_denied = visibility(
        VisibilityPredicate::Always,
        VisibilityPredicate::Always,
        VisibilityPredicate::Never,
        VisibilityPredicate::Always,
        VisibilityPredicate::Always,
    );
    let without_device_parents = rows(
        repository,
        &filters(prefix, Some(vec!["service"]), 50, 0),
        Some(&device_denied),
    )
    .await?;
    let mut expected = vec![fixtures.service_fhrp_id, fixtures.service_vm_id];
    expected.sort_unstable();
    assert_eq!(
        sorted_ids(&without_device_parents),
        expected,
        "a denied device parent hides exactly the device-parented services"
    );

    let vm_denied = visibility(
        VisibilityPredicate::Always,
        VisibilityPredicate::Always,
        VisibilityPredicate::Always,
        VisibilityPredicate::Never,
        VisibilityPredicate::Always,
    );
    let without_vm_parents = rows(
        repository,
        &filters(prefix, Some(vec!["service"]), 50, 0),
        Some(&vm_denied),
    )
    .await?;
    let mut expected = vec![
        fixtures.service_bound_id,
        fixtures.service_parent_ip_id,
        fixtures.service_addressless_id,
        fixtures.service_fhrp_id,
        fixtures.service_other_tenant_id,
    ];
    expected.sort_unstable();
    assert_eq!(
        sorted_ids(&without_vm_parents),
        expected,
        "a denied virtual-machine parent hides exactly the VM-parented service"
    );

    let fhrp_denied = visibility(
        VisibilityPredicate::Always,
        VisibilityPredicate::Always,
        VisibilityPredicate::Always,
        VisibilityPredicate::Always,
        VisibilityPredicate::Never,
    );
    let without_fhrp_parents = rows(
        repository,
        &filters(prefix, Some(vec!["service"]), 50, 0),
        Some(&fhrp_denied),
    )
    .await?;
    let mut expected = vec![
        fixtures.service_bound_id,
        fixtures.service_parent_ip_id,
        fixtures.service_addressless_id,
        fixtures.service_other_tenant_id,
        fixtures.service_vm_id,
    ];
    expected.sort_unstable();
    assert_eq!(
        sorted_ids(&without_fhrp_parents),
        expected,
        "the fhrp-group leg decides exactly the fhrp-group-parented service"
    );
    Ok(())
}

async fn assert_parent_facets_scope_service_rows(
    repository: &SqlxDiscoveryRepository,
    fixtures: &Fixtures,
) -> TestResult {
    let prefix = fixtures.prefix.as_str();
    let device_tenant = typed_tenant_visible("dcim.device", fixtures.tenant_a);
    let vm_tenant = typed_tenant_visible("virtualization.virtualmachine", fixtures.tenant_a);

    // Device and VM parents scoped to tenant A; the fhrp-group parent has no
    // tenant facet of its own, so its own leg keeps it.
    let tenant_scoped = visibility(
        VisibilityPredicate::Always,
        VisibilityPredicate::Always,
        device_tenant.clone(),
        vm_tenant,
        VisibilityPredicate::Always,
    );
    let scoped = rows(
        repository,
        &filters(prefix, Some(vec!["service"]), 50, 0),
        Some(&tenant_scoped),
    )
    .await?;
    assert_eq!(
        names(&scoped),
        vec![
            service(prefix, "bound"),
            service(prefix, "fhrp"),
            service(prefix, "parent"),
            service(prefix, "vm"),
        ],
        "only the tenant-A parents survive, in host_name order"
    );
    let scoped_ids = sorted_ids(&scoped);
    assert!(
        !scoped_ids.contains(&fixtures.service_addressless_id),
        "a NULL parent tenant must not satisfy a tenant comparison"
    );
    assert!(
        !scoped_ids.contains(&fixtures.service_other_tenant_id),
        "a tenant-B parent is outside the projection"
    );

    // The same facet comparison on the fhrp-group leg: the parent has no
    // tenant column, so the NULL facet fails closed instead of allowing.
    let fhrp_tenant = visibility(
        VisibilityPredicate::Always,
        VisibilityPredicate::Always,
        VisibilityPredicate::Always,
        VisibilityPredicate::Always,
        device_tenant,
    );
    let fhrp_hidden = rows(
        repository,
        &filters(prefix, Some(vec!["service"]), 50, 0),
        Some(&fhrp_tenant),
    )
    .await?;
    assert!(
        !sorted_ids(&fhrp_hidden).contains(&fixtures.service_fhrp_id),
        "a facet comparison must never be satisfied by the fhrp parent's NULL facets"
    );
    assert_eq!(fhrp_hidden.len(), 5);
    Ok(())
}

/// The row predicate lives in the WHERE clause: a hidden candidate must not
/// consume a page slot, and no offset may answer with a phantom page.
async fn assert_pagination_precedes_limit(
    repository: &SqlxDiscoveryRepository,
    fixtures: &Fixtures,
) -> TestResult {
    let prefix = fixtures.prefix.as_str();
    let tenant_scoped = visibility(
        VisibilityPredicate::Always,
        VisibilityPredicate::Always,
        typed_tenant_visible("dcim.device", fixtures.tenant_a),
        typed_tenant_visible("virtualization.virtualmachine", fixtures.tenant_a),
        VisibilityPredicate::Always,
    );

    let full = rows(
        repository,
        &filters(prefix, Some(vec!["service"]), 50, 0),
        Some(&tenant_scoped),
    )
    .await?;
    assert_eq!(
        names(&full),
        vec![
            service(prefix, "bound"),
            service(prefix, "fhrp"),
            service(prefix, "parent"),
            service(prefix, "vm"),
        ]
    );

    // `-svc-iz-tenant` sorts between `-svc-fhrp` and `-svc-parent` and is
    // hidden, so a filter applied after LIMIT/OFFSET would leave a hole here.
    let mut paged = Vec::new();
    for offset in 0..5 {
        let page = rows(
            repository,
            &filters(prefix, Some(vec!["service"]), 1, offset),
            Some(&tenant_scoped),
        )
        .await?;
        paged.push(names(&page));
    }
    assert_eq!(
        paged,
        vec![
            vec![service(prefix, "bound")],
            vec![service(prefix, "fhrp")],
            vec![service(prefix, "parent")],
            vec![service(prefix, "vm")],
            Vec::<String>::new(),
        ],
        "one-row pages must walk the visible rows without a phantom slot"
    );

    let middle = rows(
        repository,
        &filters(prefix, Some(vec!["service"]), 2, 1),
        Some(&tenant_scoped),
    )
    .await?;
    assert_eq!(
        names(&middle),
        vec![service(prefix, "fhrp"), service(prefix, "parent")],
        "the hidden candidate must not shift a two-row page"
    );
    Ok(())
}

/// The id-keyed batch read is host-only by construction: with a restrictive
/// predicate that every fixture host satisfies, a service id still resolves to
/// nothing, exactly like an unknown id.
async fn assert_visible_host_ids_exclude_services(
    repository: &SqlxDiscoveryRepository,
    fixtures: &Fixtures,
) -> TestResult {
    let mut requested = fixtures.host_ids();
    requested.extend(fixtures.service_ids());
    requested.push(Uuid::now_v7());

    let status_scoped = VisibilityPredicate::Eq {
        facet: Facet::Status,
        value: "active".to_string(),
    };
    let mut admitted = repository
        .list_visible_host_ids(&requested, &status_scoped)
        .await?;
    admitted.sort_unstable();
    let mut expected = fixtures.host_ids();
    expected.sort_unstable();
    assert_eq!(
        admitted, expected,
        "service ids and unknown ids fall outside the host-only id projection"
    );

    let never = repository
        .list_visible_host_ids(&requested, &VisibilityPredicate::Never)
        .await?;
    assert!(never.is_empty(), "a Never predicate admits no id");
    Ok(())
}

// ---------------------------------------------------------------------------
// Scenario
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires database (runs in the DB lane; creates its own migrated database)"]
async fn discovery_service_candidates_and_visibility() -> TestResult {
    let (pool, url) = isolated_pool("pip425_disc").await?;
    let outcome = scenario(&pool).await;
    drop_pool(pool, &url).await;
    outcome
}

async fn scenario(pool: &PgPool) -> TestResult {
    let fixtures = insert_fixtures(pool).await?;
    let repository = SqlxDiscoveryRepository::new(pool.clone());

    assert_default_read_is_host_only(&repository, &fixtures).await?;
    assert_service_candidates(&repository, &fixtures).await?;
    assert_status_allow_lists_keep_facet_less_parents(&repository, &fixtures).await?;
    assert_dangling_row_survives(pool, &fixtures).await?;
    assert_service_leg_denies_every_row(&repository, &fixtures).await?;
    assert_parent_legs_deny_by_kind(&repository, &fixtures).await?;
    assert_parent_facets_scope_service_rows(&repository, &fixtures).await?;
    assert_pagination_precedes_limit(&repository, &fixtures).await?;
    assert_visible_host_ids_exclude_services(&repository, &fixtures).await
}
