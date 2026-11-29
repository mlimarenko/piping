//! PIP-424 first unit: explicitly selected `ipam_ipaddress` candidates in the
//! inventory discovery read model.
//!
//! The discovery CTE gains an `ip_address` arm, but it is not a general address
//! list: a row exists only when an operator stored an `ip_address` monitoring
//! assignment for that exact address. The host-only kind set stays unchanged;
//! the public targetable set includes the address kind, and the assignment gate
//! above still decides which addresses it can return.
//!
//! Load-bearing properties:
//!
//! - the row's identity is the IP itself: its own UUID, its own address, its own
//!   DNS name (empty means "no target name", never the parent hostname) and its
//!   own tenant;
//! - the same address in two VRFs is two rows with two stable ids;
//! - a parented address must resolve through its advertised polymorphic type to
//!   the owner (device of an interface, virtual machine of a vminterface, or the
//!   FHRP group); a dangling or unknown parent is excluded rather than remapped;
//! - visibility is the IP object leg AND the owner's leg, while a parentless
//!   address has no parent leg to satisfy.
//!
//! The suite creates its own migrated database, so it needs the Postgres server
//! only (no pre-seeded schema, no Redis).

mod common;

use std::collections::HashMap;

use piping_inventory_domain::access_control::domain::{Facet, VisibilityPredicate};
use piping_inventory_domain::inventory::domain::{
    DiscoveryHostFilters, DiscoveryHostRow, DiscoveryIpAddressParentVisibility,
    DiscoveryServiceParentVisibility, DiscoveryVisibility, IP_ADDRESS_DISCOVERY_KIND,
};
use piping_inventory_domain::inventory::infrastructure::persistence::{
    DiscoveryRepository, SqlxDiscoveryRepository,
};
use sqlx::migrate::MigrateDatabase;
use sqlx::{PgPool, Postgres};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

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

async fn insert_vrf(pool: &PgPool, name: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO ipam_vrf (id, custom_field_data, name, rd, enforce_unique, description, comments) \
         VALUES ($1, '{}'::jsonb, $2, NULL, false, '', '')",
    )
    .bind(id)
    .bind(name)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn insert_profile(pool: &PgPool, name: &str) -> TestResult<Uuid> {
    Ok(sqlx::query_scalar(
        "INSERT INTO monitoring_profile (name, slug, enabled) VALUES ($1, $1, true) RETURNING id",
    )
    .bind(name)
    .fetch_one(pool)
    .await?)
}

async fn insert_ip(
    pool: &PgPool,
    address: &str,
    dns_name: &str,
    tenant_id: Option<Uuid>,
    vrf_id: Option<Uuid>,
    assigned: Option<(Uuid, Uuid)>,
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let (assigned_type, assigned_id) = match assigned {
        Some((content_type_id, object_id)) => (Some(content_type_id), Some(object_id)),
        None => (None, None),
    };
    sqlx::query(
        "INSERT INTO ipam_ipaddress (id, custom_field_data, address, status, dns_name, \
         description, comments, tenant_id, vrf_id, assigned_object_type_id, assigned_object_id) \
         VALUES ($1, '{}'::jsonb, $2::inet, 'active', $3, '', '', $4, $5, $6, $7)",
    )
    .bind(id)
    .bind(address)
    .bind(dns_name)
    .bind(tenant_id)
    .bind(vrf_id)
    .bind(assigned_type)
    .bind(assigned_id)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn assign_ip(pool: &PgPool, profile_id: Uuid, ip_id: Uuid, enabled: bool) -> TestResult {
    sqlx::query(
        "INSERT INTO monitoring_profile_assignment (profile_id, scope_type, scope_id, weight, enabled) \
         VALUES ($1, $2, $3, 0, $4)",
    )
    .bind(profile_id)
    .bind(IP_ADDRESS_DISCOVERY_KIND)
    .bind(ip_id)
    .bind(enabled)
    .execute(pool)
    .await?;
    Ok(())
}

async fn insert_interface(pool: &PgPool, device_id: Uuid, name: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_interface (id, custom_field_data, name, label, description, \
         mark_connected, enabled, _name, type, mgmt_only, device_id) \
         VALUES ($1, '{}'::jsonb, $2, '', '', false, true, $2, '1000base-t', false, $3)",
    )
    .bind(id)
    .bind(name)
    .bind(device_id)
    .execute(pool)
    .await?;
    Ok(id)
}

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

async fn insert_vm_interface(pool: &PgPool, vm_id: Uuid, name: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO virtualization_vminterface (custom_field_data, id, enabled, mtu, mode, \
         name, _name, description, virtual_machine_id) \
         VALUES ('{}'::jsonb, $1, true, NULL, NULL, $2, $2, '', $3)",
    )
    .bind(id)
    .bind(name)
    .bind(vm_id)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn insert_fhrp_group(pool: &PgPool, name: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO ipam_fhrpgroup (id, custom_field_data, group_id, name, protocol, description, comments) \
         VALUES ($1, '{}'::jsonb, 1, $2, 'vrrp', '', '')",
    )
    .bind(id)
    .bind(name)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn insert_service(
    pool: &PgPool,
    name: &str,
    parent_type_id: Uuid,
    parent_id: Uuid,
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO ipam_service (id, custom_field_data, name, description, comments, \
         parent_object_id, parent_object_type_id, port_mappings, tags) \
         VALUES ($1, '{}'::jsonb, $2, '', '', $3, $4, $5, $6)",
    )
    .bind(id)
    .bind(name)
    .bind(parent_id)
    .bind(parent_type_id)
    .bind(vec!["tcp/9100".to_string()])
    .bind(Vec::<String>::new())
    .execute(pool)
    .await?;
    Ok(id)
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

struct Fixtures {
    device_id: Uuid,
    device_name: String,
    /// Site of `device_id` and `vm_id`; its status is `active`.
    site_id: Uuid,
    /// Device in a site whose status the default allow-list does not name.
    inactive_device_id: Uuid,
    vm_id: Uuid,
    vm_name: String,
    interface_name: String,
    vm_interface_name: String,
    fhrp_id: Uuid,
    fhrp_name: String,
    tenant_a: Uuid,
    tenant_b: Uuid,
    vrf_a: Uuid,
    vrf_a_name: String,
    vrf_b: Uuid,
    vrf_b_name: String,
    /// Selected parentless address with its own DNS name and tenant.
    parentless_id: Uuid,
    parentless_dns: String,
    /// Address never selected by an `ip_address` assignment.
    unselected_id: Uuid,
    /// Same address in two different VRFs: two identities.
    vrf_a_ip_id: Uuid,
    vrf_b_ip_id: Uuid,
    same_address: String,
    /// IPv6 selected address.
    ipv6_id: Uuid,
    ipv6_dns: String,
    /// Parented addresses.
    interface_ip_id: Uuid,
    interface_dns: String,
    vm_ip_id: Uuid,
    fhrp_ip_id: Uuid,
    /// Selected with a disabled assignment: still a candidate.
    disabled_id: Uuid,
    /// Assigned to a missing interface.
    dangling_id: Uuid,
    /// Assigned to an object whose type is not an IP assignment target.
    unknown_parent_id: Uuid,
    service_id: Uuid,
}

impl Fixtures {
    fn host_ids(&self) -> Vec<Uuid> {
        vec![self.device_id, self.inactive_device_id, self.vm_id]
    }

    fn selected_ip_ids(&self) -> Vec<Uuid> {
        vec![
            self.parentless_id,
            self.vrf_a_ip_id,
            self.vrf_b_ip_id,
            self.ipv6_id,
            self.interface_ip_id,
            self.vm_ip_id,
            self.fhrp_ip_id,
            self.disabled_id,
        ]
    }

    fn parentless_selected_ids(&self) -> Vec<Uuid> {
        vec![
            self.parentless_id,
            self.vrf_a_ip_id,
            self.vrf_b_ip_id,
            self.ipv6_id,
            self.disabled_id,
        ]
    }
}

async fn insert_fixtures(pool: &PgPool) -> TestResult<Fixtures> {
    let prefix = format!("pip424ip-{}", Uuid::now_v7().simple());
    let (device_id, device_name) = common::seed_device(pool, &prefix).await?;
    let site_id: Uuid = sqlx::query_scalar("SELECT site_id FROM dcim_device WHERE id = $1")
        .bind(device_id)
        .fetch_one(pool)
        .await?;

    // A second device in its own site, moved to a status the default SD
    // site-status allow-list (`["active"]`) never names. It proves that the
    // address exemption below does not switch the site policy off for hosts.
    // A short prefix keeps the seed names inside their `varchar(64)` columns.
    let (inactive_device_id, _) = common::seed_device(pool, "pip424-inactive").await?;
    sqlx::query(
        "UPDATE dcim_site SET status = 'planned' \
         WHERE id = (SELECT site_id FROM dcim_device WHERE id = $1)",
    )
    .bind(inactive_device_id)
    .execute(pool)
    .await?;

    let tenant_a = insert_tenant(pool, &format!("{prefix}-tenant-a")).await?;
    let tenant_b = insert_tenant(pool, &format!("{prefix}-tenant-b")).await?;
    // The device owner carries tenant A; the VM owner carries tenant B, so a
    // parent facet can never be satisfied by the address's own NULL tenant.
    sqlx::query("UPDATE dcim_device SET tenant_id = $2 WHERE id = $1")
        .bind(device_id)
        .bind(tenant_a)
        .execute(pool)
        .await?;

    let vrf_a_name = format!("{prefix}-vrf-a");
    let vrf_b_name = format!("{prefix}-vrf-b");
    let vrf_a = insert_vrf(pool, &vrf_a_name).await?;
    let vrf_b = insert_vrf(pool, &vrf_b_name).await?;

    let profile_id = insert_profile(pool, &format!("{prefix}-profile")).await?;

    let interface_name = format!("{prefix}-eth0");
    let interface_id = insert_interface(pool, device_id, &interface_name).await?;
    let vm_name = format!("{prefix}-vm");
    let vm_id = insert_vm(pool, &vm_name, site_id, Some(tenant_b)).await?;
    let vm_interface_name = format!("{prefix}-veth0");
    let vm_interface_id = insert_vm_interface(pool, vm_id, &vm_interface_name).await?;
    let fhrp_name = format!("{prefix}-fhrp");
    let fhrp_id = insert_fhrp_group(pool, &fhrp_name).await?;

    let interface_type = content_type(pool, "dcim", "interface").await?;
    let vm_interface_type = content_type(pool, "virtualization", "vminterface").await?;
    let fhrp_type = content_type(pool, "ipam", "fhrpgroup").await?;
    let device_type = content_type(pool, "dcim", "device").await?;

    let parentless_dns = format!("{prefix}-parentless.example");
    let parentless_id = insert_ip(
        pool,
        "192.0.2.10/24",
        &parentless_dns,
        Some(tenant_a),
        None,
        None,
    )
    .await?;
    assign_ip(pool, profile_id, parentless_id, true).await?;

    let unselected_id = insert_ip(pool, "192.0.2.11/24", "", None, None, None).await?;

    let same_address = "198.51.100.5/32".to_string();
    let vrf_a_ip_id = insert_ip(pool, &same_address, "", None, Some(vrf_a), None).await?;
    let vrf_b_ip_id = insert_ip(pool, &same_address, "", None, Some(vrf_b), None).await?;
    assign_ip(pool, profile_id, vrf_a_ip_id, true).await?;
    assign_ip(pool, profile_id, vrf_b_ip_id, true).await?;

    let ipv6_dns = format!("{prefix}-v6.example");
    let ipv6_id = insert_ip(pool, "2001:db8::5/64", &ipv6_dns, None, None, None).await?;
    assign_ip(pool, profile_id, ipv6_id, true).await?;

    let interface_dns = format!("{prefix}-iface.example");
    let interface_ip_id = insert_ip(
        pool,
        "203.0.113.7/24",
        &interface_dns,
        None,
        None,
        Some((interface_type, interface_id)),
    )
    .await?;
    assign_ip(pool, profile_id, interface_ip_id, true).await?;

    let vm_ip_id = insert_ip(
        pool,
        "203.0.113.8/24",
        "",
        None,
        None,
        Some((vm_interface_type, vm_interface_id)),
    )
    .await?;
    assign_ip(pool, profile_id, vm_ip_id, true).await?;

    let fhrp_ip_id = insert_ip(
        pool,
        "203.0.113.9/24",
        "",
        None,
        None,
        Some((fhrp_type, fhrp_id)),
    )
    .await?;
    assign_ip(pool, profile_id, fhrp_ip_id, true).await?;

    let disabled_id = insert_ip(pool, "203.0.113.10/24", "", None, None, None).await?;
    assign_ip(pool, profile_id, disabled_id, false).await?;

    let dangling_id = insert_ip(
        pool,
        "203.0.113.11/24",
        "",
        None,
        None,
        Some((interface_type, Uuid::now_v7())),
    )
    .await?;
    assign_ip(pool, profile_id, dangling_id, true).await?;

    let unknown_parent_id = insert_ip(
        pool,
        "203.0.113.12/24",
        "",
        None,
        None,
        Some((device_type, Uuid::now_v7())),
    )
    .await?;
    assign_ip(pool, profile_id, unknown_parent_id, true).await?;

    let service_id = insert_service(pool, &format!("{prefix}-svc"), device_type, device_id).await?;

    Ok(Fixtures {
        device_id,
        device_name,
        site_id,
        inactive_device_id,
        vm_id,
        vm_name,
        interface_name,
        vm_interface_name,
        fhrp_id,
        fhrp_name,
        tenant_a,
        tenant_b,
        vrf_a,
        vrf_a_name,
        vrf_b,
        vrf_b_name,
        parentless_id,
        parentless_dns,
        unselected_id,
        vrf_a_ip_id,
        vrf_b_ip_id,
        same_address,
        ipv6_id,
        ipv6_dns,
        interface_ip_id,
        interface_dns,
        vm_ip_id,
        fhrp_ip_id,
        disabled_id,
        dangling_id,
        unknown_parent_id,
        service_id,
    })
}

// ---------------------------------------------------------------------------
// Query helpers
// ---------------------------------------------------------------------------

fn filters(kinds: Option<Vec<String>>) -> DiscoveryHostFilters {
    DiscoveryHostFilters {
        kinds,
        fetch_limit: 200,
        fetch_offset: 0,
        ..DiscoveryHostFilters::default()
    }
}

fn ip_filters() -> DiscoveryHostFilters {
    filters(Some(vec![IP_ADDRESS_DISCOVERY_KIND.to_string()]))
}

fn visibility(
    ip_addresses: VisibilityPredicate,
    interface_device: VisibilityPredicate,
    vm_interface: VisibilityPredicate,
    fhrp_group: VisibilityPredicate,
) -> DiscoveryVisibility {
    DiscoveryVisibility {
        hosts: VisibilityPredicate::Always,
        services: VisibilityPredicate::Never,
        service_parents: DiscoveryServiceParentVisibility::never(),
        ip_addresses,
        ip_address_parents: DiscoveryIpAddressParentVisibility {
            interface_device,
            vm_interface,
            fhrp_group,
        },
    }
}

async fn rows(
    repository: &SqlxDiscoveryRepository,
    filters: &DiscoveryHostFilters,
    visibility: Option<&DiscoveryVisibility>,
) -> TestResult<Vec<DiscoveryHostRow>> {
    Ok(repository.list_discovery_hosts(filters, visibility).await?)
}

fn sorted_ids(rows: &[DiscoveryHostRow]) -> Vec<Uuid> {
    let mut ids: Vec<Uuid> = rows.iter().map(|row| row.host_id).collect();
    ids.sort_unstable();
    ids
}

fn sorted(mut ids: Vec<Uuid>) -> Vec<Uuid> {
    ids.sort_unstable();
    ids
}

fn by_id(rows: &[DiscoveryHostRow]) -> HashMap<Uuid, &DiscoveryHostRow> {
    rows.iter().map(|row| (row.host_id, row)).collect()
}

// ---------------------------------------------------------------------------
// Assertions
// ---------------------------------------------------------------------------

/// The canonical host and targetable views keep their exact candidate set: the
/// fail-closed default and the host-only pin stay device + virtual machine, and
/// the public targetable set is those plus `service` plus only the addresses an
/// operator explicitly assigned.
async fn assert_canonical_kinds_unchanged(
    repository: &SqlxDiscoveryRepository,
    fixtures: &Fixtures,
) -> TestResult {
    let default_rows = rows(repository, &filters(None), None).await?;
    assert_eq!(
        sorted_ids(&default_rows),
        sorted(fixtures.host_ids()),
        "the default read stays device + virtual machine"
    );

    let pinned = rows(
        repository,
        &DiscoveryHostFilters {
            fetch_limit: 200,
            ..DiscoveryHostFilters::host_only()
        },
        None,
    )
    .await?;
    assert_eq!(sorted_ids(&pinned), sorted(fixtures.host_ids()));

    let service_aware = rows(
        repository,
        &filters(Some(DiscoveryHostFilters::all_kinds())),
        None,
    )
    .await?;
    let mut expected = fixtures.host_ids();
    expected.push(fixtures.service_id);
    expected.extend(fixtures.selected_ip_ids());
    assert_eq!(
        sorted_ids(&service_aware),
        sorted(expected),
        "the targetable set is hosts + service + the explicitly assigned addresses"
    );
    // The assignment gate still decides the address selection, so widening the
    // kind list to the public default never publishes an unselected record.
    for absent in [
        fixtures.unselected_id,
        fixtures.dangling_id,
        fixtures.unknown_parent_id,
    ] {
        assert!(
            !service_aware.iter().any(|row| row.host_id == absent),
            "address {absent} is unassigned and must stay outside the default set"
        );
    }
    assert!(
        service_aware
            .iter()
            .filter(|row| row.kind == IP_ADDRESS_DISCOVERY_KIND)
            .all(|row| row.ip_address.is_some()),
        "an admitted address row keeps its typed facts"
    );
    Ok(())
}

/// Only explicitly selected addresses exist, and an unselected or
/// unresolvable one never appears.
async fn assert_candidates(
    repository: &SqlxDiscoveryRepository,
    fixtures: &Fixtures,
) -> TestResult {
    let ip_rows = rows(repository, &ip_filters(), None).await?;
    assert_eq!(
        sorted_ids(&ip_rows),
        sorted(fixtures.selected_ip_ids()),
        "selected addresses are candidates; an unselected, dangling-parent or \
         unknown-parent-type address is not"
    );
    assert!(
        ip_rows
            .iter()
            .all(|row| row.kind == IP_ADDRESS_DISCOVERY_KIND)
    );
    assert!(ip_rows.iter().all(|row| row.ip_address.is_some()));
    for absent in [
        fixtures.unselected_id,
        fixtures.dangling_id,
        fixtures.unknown_parent_id,
    ] {
        assert!(
            !ip_rows.iter().any(|row| row.host_id == absent),
            "address {absent} must not be a candidate"
        );
    }
    Ok(())
}

async fn assert_identity_and_metadata(
    repository: &SqlxDiscoveryRepository,
    fixtures: &Fixtures,
) -> TestResult {
    let ip_rows = rows(repository, &ip_filters(), None).await?;
    let indexed = by_id(&ip_rows);

    let parentless = indexed
        .get(&fixtures.parentless_id)
        .ok_or("parentless selected address is missing")?;
    assert_eq!(parentless.host_address, "192.0.2.10");
    assert_eq!(parentless.host_name, fixtures.parentless_dns);
    assert_eq!(parentless.tenant_id, Some(fixtures.tenant_a));
    assert_eq!(
        parentless.site_id, None,
        "an address has no site of its own"
    );
    let facts = parentless
        .ip_address
        .as_ref()
        .ok_or("parentless address lost its typed facts")?;
    assert_eq!(facts.cidr, "192.0.2.10/24");
    assert_eq!(facts.family, 4);
    assert_eq!(facts.dns_name, fixtures.parentless_dns);
    assert_eq!(facts.vrf_id, None);
    assert_eq!(facts.vrf_name, None);
    assert_eq!(
        facts.assigned_parent, None,
        "a parentless address has no parent identity to invent"
    );

    // Same address, two VRFs: two ids, one address string, distinct metadata.
    let vrf_a = indexed
        .get(&fixtures.vrf_a_ip_id)
        .ok_or("VRF A address is missing")?;
    let vrf_b = indexed
        .get(&fixtures.vrf_b_ip_id)
        .ok_or("VRF B address is missing")?;
    assert_ne!(vrf_a.host_id, vrf_b.host_id);
    assert_eq!(vrf_a.host_address, "198.51.100.5");
    assert_eq!(vrf_b.host_address, "198.51.100.5");
    assert_eq!(vrf_a.host_name, "", "an absent DNS name is not fabricated");
    assert_eq!(vrf_b.host_name, "");
    let vrf_a_facts = vrf_a.ip_address.as_ref().ok_or("VRF A facts")?;
    let vrf_b_facts = vrf_b.ip_address.as_ref().ok_or("VRF B facts")?;
    assert_eq!(vrf_a_facts.vrf_id, Some(fixtures.vrf_a));
    assert_eq!(vrf_b_facts.vrf_id, Some(fixtures.vrf_b));
    assert_eq!(
        vrf_a_facts.vrf_name.as_deref(),
        Some(fixtures.vrf_a_name.as_str())
    );
    assert_eq!(
        vrf_b_facts.vrf_name.as_deref(),
        Some(fixtures.vrf_b_name.as_str())
    );
    assert_eq!(vrf_a_facts.cidr, fixtures.same_address);
    assert_eq!(vrf_a_facts.family, 4);

    let ipv6 = indexed
        .get(&fixtures.ipv6_id)
        .ok_or("IPv6 address is missing")?;
    assert_eq!(ipv6.host_address, "2001:db8::5");
    assert_eq!(ipv6.host_name, fixtures.ipv6_dns);
    let ipv6_facts = ipv6.ip_address.as_ref().ok_or("IPv6 facts")?;
    assert_eq!(ipv6_facts.cidr, "2001:db8::5/64");
    assert_eq!(ipv6_facts.family, 6);

    // Parented rows name the owner, never themselves as a host.
    let interface_ip = indexed
        .get(&fixtures.interface_ip_id)
        .ok_or("interface-parented address is missing")?;
    assert_eq!(interface_ip.host_name, fixtures.interface_dns);
    let interface_parent = interface_ip
        .ip_address
        .as_ref()
        .and_then(|facts| facts.assigned_parent.as_ref())
        .ok_or("interface parent is missing")?;
    assert_eq!(interface_parent.id, fixtures.device_id);
    assert_eq!(interface_parent.kind, "device");
    assert!(
        interface_parent.name.contains(&fixtures.device_name)
            && interface_parent.name.contains(&fixtures.interface_name),
        "the parent label names the device and its interface: {}",
        interface_parent.name
    );

    let vm_ip = indexed
        .get(&fixtures.vm_ip_id)
        .ok_or("vminterface-parented address is missing")?;
    let vm_parent = vm_ip
        .ip_address
        .as_ref()
        .and_then(|facts| facts.assigned_parent.as_ref())
        .ok_or("virtual-machine parent is missing")?;
    assert_eq!(vm_parent.id, fixtures.vm_id);
    assert_eq!(vm_parent.kind, "virtual_machine");
    assert!(vm_parent.name.contains(&fixtures.vm_name));
    assert!(vm_parent.name.contains(&fixtures.vm_interface_name));

    let fhrp_ip = indexed
        .get(&fixtures.fhrp_ip_id)
        .ok_or("fhrp-parented address is missing")?;
    let fhrp_parent = fhrp_ip
        .ip_address
        .as_ref()
        .and_then(|facts| facts.assigned_parent.as_ref())
        .ok_or("FHRP parent is missing")?;
    assert_eq!(fhrp_parent.id, fixtures.fhrp_id);
    assert_eq!(fhrp_parent.kind, "fhrpgroup");
    assert_eq!(fhrp_parent.name, fixtures.fhrp_name);

    let disabled = indexed
        .get(&fixtures.disabled_id)
        .ok_or("disabled-assignment address is missing")?;
    assert_eq!(disabled.kind, IP_ADDRESS_DISCOVERY_KIND);
    Ok(())
}

async fn assert_visibility(
    repository: &SqlxDiscoveryRepository,
    fixtures: &Fixtures,
) -> TestResult {
    // The host-only projection denies the IP legs: no address is admitted.
    let hosts_only = DiscoveryVisibility::hosts_only(VisibilityPredicate::Always);
    let hidden = rows(repository, &ip_filters(), Some(&hosts_only)).await?;
    assert!(hidden.is_empty());

    // The address leg alone decides a parentless row.
    let ip_only = visibility(
        VisibilityPredicate::Always,
        VisibilityPredicate::Never,
        VisibilityPredicate::Never,
        VisibilityPredicate::Never,
    );
    let parentless = rows(repository, &ip_filters(), Some(&ip_only)).await?;
    assert_eq!(
        sorted_ids(&parentless),
        sorted(fixtures.parentless_selected_ids()),
        "a parented address needs its owner's leg; a parentless one does not"
    );

    // Each parent kind has its own owner leg.
    let interface_only = visibility(
        VisibilityPredicate::Always,
        VisibilityPredicate::Always,
        VisibilityPredicate::Never,
        VisibilityPredicate::Never,
    );
    let interface_rows = rows(repository, &ip_filters(), Some(&interface_only)).await?;
    let mut expected = fixtures.parentless_selected_ids();
    expected.push(fixtures.interface_ip_id);
    assert_eq!(sorted_ids(&interface_rows), sorted(expected));

    let vm_only = visibility(
        VisibilityPredicate::Always,
        VisibilityPredicate::Never,
        VisibilityPredicate::Always,
        VisibilityPredicate::Never,
    );
    let vm_rows = rows(repository, &ip_filters(), Some(&vm_only)).await?;
    let mut expected = fixtures.parentless_selected_ids();
    expected.push(fixtures.vm_ip_id);
    assert_eq!(sorted_ids(&vm_rows), sorted(expected));

    let fhrp_only = visibility(
        VisibilityPredicate::Always,
        VisibilityPredicate::Never,
        VisibilityPredicate::Never,
        VisibilityPredicate::Always,
    );
    let fhrp_rows = rows(repository, &ip_filters(), Some(&fhrp_only)).await?;
    let mut expected = fixtures.parentless_selected_ids();
    expected.push(fixtures.fhrp_ip_id);
    assert_eq!(sorted_ids(&fhrp_rows), sorted(expected));

    // The IP's own tenant facet is its own record: only the selected address
    // with tenant A survives, never the NULL-tenant rows.
    let own_tenant = visibility(
        VisibilityPredicate::Eq {
            facet: Facet::TenantId,
            value: fixtures.tenant_a.to_string(),
        },
        VisibilityPredicate::Never,
        VisibilityPredicate::Never,
        VisibilityPredicate::Never,
    );
    let own_tenant_rows = rows(repository, &ip_filters(), Some(&own_tenant)).await?;
    assert_eq!(
        sorted_ids(&own_tenant_rows),
        vec![fixtures.parentless_id],
        "a fact inherited from the parent is never read as the address's own"
    );

    // The owner's tenant facet decides the parent leg: the interface address's
    // own tenant is NULL, so only the device's tenant A can admit it.
    let owner_tenant_a = visibility(
        VisibilityPredicate::Always,
        VisibilityPredicate::Eq {
            facet: Facet::TenantId,
            value: fixtures.tenant_a.to_string(),
        },
        VisibilityPredicate::Never,
        VisibilityPredicate::Never,
    );
    let owner_a_rows = rows(repository, &ip_filters(), Some(&owner_tenant_a)).await?;
    let mut expected = fixtures.parentless_selected_ids();
    expected.push(fixtures.interface_ip_id);
    assert_eq!(sorted_ids(&owner_a_rows), sorted(expected));

    let owner_tenant_b = visibility(
        VisibilityPredicate::Always,
        VisibilityPredicate::Eq {
            facet: Facet::TenantId,
            value: fixtures.tenant_b.to_string(),
        },
        VisibilityPredicate::Never,
        VisibilityPredicate::Never,
    );
    let owner_b_rows = rows(repository, &ip_filters(), Some(&owner_tenant_b)).await?;
    assert_eq!(
        sorted_ids(&owner_b_rows),
        sorted(fixtures.parentless_selected_ids()),
        "a device in another tenant does not admit its interface's address"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Default SD site-status allow-list
// ---------------------------------------------------------------------------

/// The configured SD `site_statuses` allow-list decides a *host* by the status
/// of the site the host belongs to, so it can only judge a row that carries
/// that facet. An explicitly selected `ipam_ipaddress` row projects no site at
/// all (`site_id` is NULL by construction, and the assigned object's site is
/// never inherited onto the address), so the default allow-list must not drop
/// an operator's selected address as if its site were inactive. A request that
/// names a site or a site status itself stays strict.
///
/// The SD preview, the profile preview and the coverage scan all reach this one
/// repository predicate, so a candidate that survives here is the candidate the
/// renderer publishes and the coverage view classifies as eligible.
async fn assert_default_site_allowlist(
    repository: &SqlxDiscoveryRepository,
    fixtures: &Fixtures,
) -> TestResult {
    // Exactly what `apply_sd_filter_defaults` leaves on the filters when the
    // request states no status: both allow-lists from the label settings.
    let mut defaulted = ip_filters();
    defaulted.allowed_statuses = Some(vec!["active".to_string()]);
    defaulted.allowed_site_statuses = Some(vec!["active".to_string()]);
    let kept = rows(repository, &defaulted, None).await?;
    assert_eq!(
        sorted_ids(&kept),
        sorted(fixtures.selected_ip_ids()),
        "the default site allow-list has no site facet to judge on a selected \
         address and must keep every one of them"
    );

    // The exemption is about the missing facet, not about a permissive list: an
    // allow-list that matches no site at all keeps the same addresses.
    let mut impossible_site = ip_filters();
    impossible_site.allowed_site_statuses = Some(vec!["pip424-no-such-site-status".to_string()]);
    assert_eq!(
        sorted_ids(&rows(repository, &impossible_site, None).await?),
        sorted(fixtures.selected_ip_ids()),
        "an address with no site cannot be excluded by any site status"
    );

    // An address keeps its own status comparison: the device allow-list is
    // applied to the address's own status, never skipped.
    let mut own_status = ip_filters();
    own_status.allowed_statuses = Some(vec!["pip424-no-such-device-status".to_string()]);
    assert!(
        rows(repository, &own_status, None).await?.is_empty(),
        "the allow-list still judges an address by its own status"
    );

    // An explicit request filter is the caller's own narrowing, so it stays
    // strict even when it names the status of a real site: an address has no
    // site and therefore never satisfies it.
    let mut explicit_site_status = ip_filters();
    explicit_site_status.site_status = Some("active".to_string());
    assert!(
        rows(repository, &explicit_site_status, None)
            .await?
            .is_empty(),
        "an explicit `site_status` request never admits a row without a site"
    );
    let mut explicit_site = ip_filters();
    explicit_site.site_id = Some(fixtures.site_id);
    assert!(
        rows(repository, &explicit_site, None).await?.is_empty(),
        "an explicit `site_id` request never admits a row without that site"
    );

    // Host policy is unchanged: the address exemption must not switch the site
    // allow-list off, so a device in a site the list does not name stays out of
    // the fleet while the device and VM in the allowed site stay in.
    let mut hosts_default = filters(None);
    hosts_default.allowed_site_statuses = Some(vec!["active".to_string()]);
    assert_eq!(
        sorted_ids(&rows(repository, &hosts_default, None).await?),
        sorted(vec![fixtures.device_id, fixtures.vm_id]),
        "the default site allow-list still decides a device by its site status"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Scenario
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires database (runs in the DB lane; creates its own migrated database)"]
async fn discovery_ip_address_candidates_and_visibility() -> TestResult {
    let (pool, url) = isolated_pool("pip424_disc_ip").await?;
    let outcome = scenario(&pool).await;
    drop_pool(pool, &url).await;
    outcome
}

async fn scenario(pool: &PgPool) -> TestResult {
    let fixtures = insert_fixtures(pool).await?;
    let repository = SqlxDiscoveryRepository::new(pool.clone());

    assert_canonical_kinds_unchanged(&repository, &fixtures).await?;
    assert_candidates(&repository, &fixtures).await?;
    assert_identity_and_metadata(&repository, &fixtures).await?;
    assert_default_site_allowlist(&repository, &fixtures).await?;
    assert_visibility(&repository, &fixtures).await
}
