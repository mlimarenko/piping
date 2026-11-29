//! PIP-249: monitoring target rules as the second profile-assignment source.
//!
//! Every case runs against a freshly migrated isolated database and removes the
//! migration-seeded global assignment first, so a device becomes scrape
//! eligible only through the row the case creates. The rule rows are written
//! with the canonical persistence functions and read back through the same
//! batch resolution the service-discovery render path, the machine `/sd`
//! endpoint and the coverage view use.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use piping_monitoring::application::coverage::{
    CoverageAssignmentInfo, CoverageHostEvidence, CoverageReason, CoverageState, build_coverage,
};
use piping_monitoring::application::read_model::{
    collect_scope_ids, enrich_hosts_with_monitoring_on, fetch_discovery_hosts,
    profile_assignment_matches_host,
};
use piping_monitoring::domain::{
    DiscoveryHost, MonitoringScrapeConfig, TargetRuleMatch,
};
use piping_monitoring::infrastructure::persistence::{
    self as monitoring_persistence, HostScopeIds,
};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::domain::DiscoveryHostFilters;
use serde_json::json;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn rule(value: serde_json::Value) -> TargetRuleMatch {
    TargetRuleMatch::parse(&value).expect("valid target rule match")
}

async fn clear_global_assignments(pool: &sqlx::PgPool) -> TestResult {
    sqlx::query("DELETE FROM monitoring_profile_assignment WHERE scope_type = 'global'")
        .execute(pool)
        .await?;
    Ok(())
}

/// A profile whose only item is the migrated `node` exporter.
async fn seed_node_profile(pool: &sqlx::PgPool, slug: &str) -> TestResult<Uuid> {
    let profile_id: Uuid = sqlx::query_scalar(
        "INSERT INTO monitoring_profile (name, slug, enabled) VALUES ($1, $1, true) RETURNING id",
    )
    .bind(slug)
    .fetch_one(pool)
    .await?;
    let inserted = sqlx::query(
        "INSERT INTO monitoring_profile_item (profile_id, exporter_id, enabled, sort_order, labels) SELECT $1, id, true, 0, '{}'::jsonb FROM monitoring_exporter WHERE slug = 'node'",
    )
    .bind(profile_id)
    .execute(pool)
    .await?
    .rows_affected();
    assert_eq!(inserted, 1, "fixture requires the migrated node exporter");
    Ok(profile_id)
}

async fn insert_tag(pool: &sqlx::PgPool, slug: &str) -> TestResult<String> {
    let tag_id: Uuid =
        sqlx::query_scalar("INSERT INTO inventory_tag (name, slug) VALUES ($1, $1) RETURNING id")
            .bind(slug)
            .fetch_one(pool)
            .await?;
    Ok(tag_id.to_string())
}

async fn insert_platform(pool: &sqlx::PgPool, slug: &str) -> TestResult<Uuid> {
    Ok(sqlx::query_scalar(
        r#"
        INSERT INTO dcim_platform (custom_field_data, name, slug, description, level, lft, rght, tree_id, comments)
        VALUES ('{}'::jsonb, $1, $1, '', 0, 0, 0, 0, '')
        RETURNING id
        "#,
    )
    .bind(slug)
    .fetch_one(pool)
    .await?)
}

async fn set_device_tags(pool: &sqlx::PgPool, device_id: Uuid, tags: &[String]) -> TestResult {
    sqlx::query("UPDATE dcim_device SET tags = $2 WHERE id = $1")
        .bind(device_id)
        .bind(tags)
        .execute(pool)
        .await?;
    Ok(())
}

async fn set_device_platform(pool: &sqlx::PgPool, device_id: Uuid, platform: Uuid) -> TestResult {
    sqlx::query("UPDATE dcim_device SET platform_id = $2 WHERE id = $1")
        .bind(device_id)
        .bind(platform)
        .execute(pool)
        .await?;
    Ok(())
}

fn host_filters(prefix: &str) -> DiscoveryHostFilters {
    DiscoveryHostFilters {
        search: Some(prefix.to_string()),
        fetch_limit: 50,
        ..DiscoveryHostFilters::default()
    }
}

fn scrape_named<'a>(host: &'a DiscoveryHost, name: &str) -> Option<&'a MonitoringScrapeConfig> {
    host.monitoring
        .scrapes
        .iter()
        .find(|scrape| scrape.name.as_deref() == Some(name))
}

fn scrapes_named<'a>(host: &'a DiscoveryHost, name: &str) -> Vec<&'a MonitoringScrapeConfig> {
    host.monitoring
        .scrapes
        .iter()
        .filter(|scrape| scrape.name.as_deref() == Some(name))
        .collect()
}

/// Everything the render path derives from one effective profile item, without
/// the identity fields the profile assignment owns.
#[derive(Debug, PartialEq, Eq)]
struct ScrapeSignature {
    enabled: Option<bool>,
    target: Option<String>,
    target_source: Option<String>,
    job: Option<String>,
    scheme: Option<String>,
    metrics_path: Option<String>,
    port: Option<u16>,
    labels: Vec<(String, String)>,
}

fn scrape_signature(scrape: &MonitoringScrapeConfig) -> ScrapeSignature {
    let mut labels = scrape
        .labels
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect::<Vec<_>>();
    labels.sort();
    ScrapeSignature {
        enabled: scrape.enabled,
        target: scrape.target.clone(),
        target_source: scrape.target_source.clone(),
        job: scrape.job.clone(),
        scheme: scrape.scheme.clone(),
        metrics_path: scrape.metrics_path.clone(),
        port: scrape.port,
        labels,
    }
}

/// The rule row, its ordered profile set and every refusal are one transaction.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn target_rule_profile_set_round_trip_is_one_transaction() -> TestResult {
    let harness = isolated_app::harness("pip249_rules", 9).await?;
    let pool = &harness.state.db_pool;
    let suffix = common::unique_suffix();
    let first = seed_node_profile(pool, &format!("pip249-{suffix}-first")).await?;
    let second = seed_node_profile(pool, &format!("pip249-{suffix}-second")).await?;

    let match_ = rule(json!({"kind": ["device"], "status": ["active"]}));
    let created =
        monitoring_persistence::create_target_rule(pool, &match_, true, &[first, second]).await?;
    assert!(created.enabled);
    assert_eq!(created.match_, match_);
    assert_eq!(
        created
            .profiles
            .iter()
            .map(|profile| profile.profile_id)
            .collect::<Vec<_>>(),
        vec![first, second]
    );
    assert_eq!(
        created
            .profiles
            .iter()
            .map(|profile| profile.sort_order)
            .collect::<Vec<_>>(),
        vec![0, 1]
    );

    let listed = monitoring_persistence::list_target_rules(pool).await?;
    assert!(listed.iter().any(|candidate| candidate.id == created.id));
    assert_eq!(
        monitoring_persistence::find_target_rule(pool, created.id)
            .await?
            .map(|candidate| candidate.profiles.len()),
        Some(2)
    );

    let replaced_match = rule(json!({"kind": ["virtual_machine"]}));
    let replaced = monitoring_persistence::replace_target_rule(
        pool,
        created.id,
        &replaced_match,
        false,
        &[second],
    )
    .await?;
    assert!(!replaced.enabled);
    assert_eq!(replaced.match_, replaced_match);
    assert_eq!(
        replaced
            .profiles
            .iter()
            .map(|profile| profile.profile_id)
            .collect::<Vec<_>>(),
        vec![second]
    );
    let children: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM monitoring_target_rule_profile WHERE rule_id = $1",
    )
    .bind(created.id)
    .fetch_one(pool)
    .await?;
    assert_eq!(children, 1, "the profile set is replaced, not appended");

    for (profiles, kind) in [
        (Vec::new(), "empty"),
        (vec![first, first], "duplicate"),
        (vec![first, Uuid::now_v7()], "unknown"),
    ] {
        let error = monitoring_persistence::create_target_rule(pool, &match_, true, &profiles)
            .await
            .err()
            .ok_or_else(|| format!("{kind} profile set must be refused"))?;
        assert!(
            matches!(&error, AppError::Validation(_)),
            "{kind} profile set: {error}"
        );
    }
    let rules: i64 = sqlx::query_scalar("SELECT count(*) FROM monitoring_target_rule")
        .fetch_one(pool)
        .await?;
    assert_eq!(rules, 1, "a refused create leaves no rule or child row");

    monitoring_persistence::delete_target_rule(pool, created.id).await?;
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM monitoring_target_rule_profile")
        .fetch_one(pool)
        .await?;
    assert_eq!(remaining, 0, "deleting the rule cascades its child rows");
    let missing = monitoring_persistence::delete_target_rule(pool, created.id)
        .await
        .err()
        .ok_or("deleting an absent rule must fail")?;
    assert!(matches!(missing, AppError::NotFound(_)));

    sqlx::query(
        "INSERT INTO monitoring_target_rule (id) SELECT uuidv7() FROM generate_series(1, 513)",
    )
    .execute(pool)
    .await?;
    let overflow = monitoring_persistence::list_target_rules(pool)
        .await
        .expect_err("management listing must refuse an incomplete rule set");
    assert!(matches!(overflow, AppError::Validation(_)));

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The rule-selected host set equals a direct inventory query on the same facts.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rule_selection_equals_the_direct_inventory_query() -> TestResult {
    let harness = isolated_app::harness("pip249_select", 10).await?;
    let state = &harness.state;
    let pool = &state.db_pool;
    let prefix = format!("pip249-select-{}", common::unique_suffix());
    let (both_id, _) = common::seed_device(pool, &prefix).await?;
    let (tagged_id, _) = common::seed_device(pool, &prefix).await?;
    let (platform_only_id, _) = common::seed_device(pool, &prefix).await?;
    clear_global_assignments(pool).await?;

    let tag_id = insert_tag(pool, &format!("{prefix}-tag")).await?;
    let platform_id = insert_platform(pool, &format!("{prefix}-platform")).await?;
    set_device_tags(pool, both_id, std::slice::from_ref(&tag_id)).await?;
    set_device_tags(pool, tagged_id, std::slice::from_ref(&tag_id)).await?;
    set_device_platform(pool, both_id, platform_id).await?;
    set_device_platform(pool, platform_only_id, platform_id).await?;

    let profile = seed_node_profile(pool, &format!("{prefix}-profile")).await?;
    let match_ = rule(json!({
        "platform": [platform_id.to_string()],
        "tag_ids": [tag_id]
    }));
    monitoring_persistence::create_target_rule(pool, &match_, true, std::slice::from_ref(&profile))
        .await?;

    let hosts =
        fetch_discovery_hosts(&state.repositories.discovery, &host_filters(&prefix), None).await?;
    assert_eq!(hosts.len(), 3);

    let mut connection = pool.acquire().await?;
    let (host_ids, site_ids, tenant_ids, role_ids) = collect_scope_ids(&hosts);
    let assignments = monitoring_persistence::fetch_profile_assignments_for_hosts(
        &mut connection,
        HostScopeIds {
            host_ids: &host_ids,
            site_ids: &site_ids,
            tenant_ids: &tenant_ids,
            role_ids: &role_ids,
        },
    )
    .await?;
    drop(connection);
    let rule_rows = assignments
        .iter()
        .filter(|assignment| assignment.source.is_some())
        .collect::<Vec<_>>();
    assert_eq!(rule_rows.len(), 1);
    assert_eq!(rule_rows[0].scope_type, "rule");

    let mut selected = hosts
        .iter()
        .filter(|host| {
            assignments
                .iter()
                .any(|assignment| profile_assignment_matches_host(host, assignment))
        })
        .map(|host| host.host_id)
        .collect::<Vec<_>>();
    selected.sort_unstable();

    let mut expected: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM dcim_device WHERE tags @> ARRAY[$1] AND platform_id = $2",
    )
    .bind(&tag_id)
    .bind(platform_id)
    .fetch_all(pool)
    .await?;
    expected.sort_unstable();

    assert_eq!(selected, expected);
    assert_eq!(selected, vec![both_id]);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Tags and the typed platform identity arrive with the batched host row.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn canonical_tags_arrive_with_the_batched_host_row() -> TestResult {
    let harness = isolated_app::harness("pip249_tags", 11).await?;
    let state = &harness.state;
    let pool = &state.db_pool;
    let prefix = format!("pip249-tags-{}", common::unique_suffix());
    let (device_id, device_name) = common::seed_device(pool, &prefix).await?;

    let first_tag = insert_tag(pool, &format!("{prefix}-first")).await?;
    let second_tag = insert_tag(pool, &format!("{prefix}-second")).await?;
    let platform_id = insert_platform(pool, &format!("{prefix}-platform")).await?;
    set_device_tags(pool, device_id, &[second_tag.clone(), first_tag.clone()]).await?;
    set_device_platform(pool, device_id, platform_id).await?;

    let filters = DiscoveryHostFilters {
        host_id: Some(device_id),
        fetch_limit: 1,
        ..DiscoveryHostFilters::default()
    };
    let hosts = fetch_discovery_hosts(&state.repositories.discovery, &filters, None).await?;
    let host = hosts.first().ok_or("discovered host")?;
    assert_eq!(host.host_name, device_name);
    assert_eq!(host.platform_id, Some(platform_id));
    let mut tags = host.tags.clone();
    tags.sort_unstable();
    assert_eq!(tags, vec![first_tag.clone(), second_tag]);

    // The same facts are a matching input only: they never become scrape labels.
    let mut connection = pool.acquire().await?;
    let (host_ids, site_ids, tenant_ids, role_ids) = collect_scope_ids(&hosts);
    let assignments = monitoring_persistence::fetch_profile_assignments_for_hosts(
        &mut connection,
        HostScopeIds {
            host_ids: &host_ids,
            site_ids: &site_ids,
            tenant_ids: &tenant_ids,
            role_ids: &role_ids,
        },
    )
    .await?;
    drop(connection);
    for assignment in &assignments {
        assert!(!assignment.merged_labels().contains_key(&first_tag));
    }

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Distinct rules and the manual assignment are additive; the manual scrape is
/// byte-identical to what it rendered before any rule existed.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rules_and_the_manual_assignment_stay_additive() -> TestResult {
    let harness = isolated_app::harness("pip249_additive", 12).await?;
    let state = &harness.state;
    let pool = &state.db_pool;
    let prefix = format!("pip249-additive-{}", common::unique_suffix());
    let (device_id, _) = common::seed_device(pool, &prefix).await?;
    clear_global_assignments(pool).await?;

    let manual_slug = format!("{prefix}-manual");
    let first_rule_slug = format!("{prefix}-rule-one");
    let second_rule_slug = format!("{prefix}-rule-two");
    let manual_profile = seed_node_profile(pool, &manual_slug).await?;
    let first_rule_profile = seed_node_profile(pool, &first_rule_slug).await?;
    let second_rule_profile = seed_node_profile(pool, &second_rule_slug).await?;
    sqlx::query(
        "INSERT INTO monitoring_profile_assignment (profile_id, scope_type, scope_id, weight, enabled, target) VALUES ($1, 'connection_target', $2, 0, true, 'manual.example')",
    )
    .bind(manual_profile)
    .bind(device_id)
    .execute(pool)
    .await?;

    let filters = DiscoveryHostFilters {
        host_id: Some(device_id),
        fetch_limit: 1,
        ..DiscoveryHostFilters::default()
    };
    let hosts = fetch_discovery_hosts(&state.repositories.discovery, &filters, None).await?;
    let mut connection = pool.acquire().await?;
    let manual_only =
        enrich_hosts_with_monitoring_on(&mut connection, &state.settings.monitoring, hosts.clone())
            .await?;
    assert_eq!(manual_only[0].monitoring.scrapes.len(), 1);
    let scrapes_before = manual_only[0].monitoring.scrapes.len();
    let manual_before = scrape_named(&manual_only[0], &manual_slug)
        .map(scrape_signature)
        .ok_or("manual scrape before rules")?;

    monitoring_persistence::create_target_rule(
        pool,
        &rule(json!({"kind": ["device"]})),
        true,
        std::slice::from_ref(&first_rule_profile),
    )
    .await?;
    monitoring_persistence::create_target_rule(
        pool,
        &rule(json!({"status": ["active"]})),
        true,
        std::slice::from_ref(&second_rule_profile),
    )
    .await?;
    // A second rule selecting the same profile is a second source, not a
    // duplicate to collapse.
    monitoring_persistence::create_target_rule(
        pool,
        &rule(json!({"kind": ["device"], "status": ["active"]})),
        true,
        std::slice::from_ref(&first_rule_profile),
    )
    .await?;

    let hosts = fetch_discovery_hosts(&state.repositories.discovery, &filters, None).await?;
    let enriched =
        enrich_hosts_with_monitoring_on(&mut connection, &state.settings.monitoring, hosts).await?;
    let host = enriched.first().ok_or("enriched host")?;
    assert_eq!(host.monitoring.scrapes.len(), scrapes_before + 3);
    assert_eq!(scrapes_named(host, &first_rule_slug).len(), 2);
    assert_eq!(scrapes_named(host, &second_rule_slug).len(), 1);
    assert_eq!(
        scrape_named(host, &manual_slug).map(scrape_signature),
        Some(manual_before)
    );
    drop(connection);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A disabled rule is a truthful candidate and a noneffective source.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn disabled_rule_keeps_its_candidate_provenance() -> TestResult {
    let harness = isolated_app::harness("pip249_disabled", 13).await?;
    let state = &harness.state;
    let pool = &state.db_pool;
    let prefix = format!("pip249-disabled-{}", common::unique_suffix());
    let (device_id, device_name) = common::seed_device(pool, &prefix).await?;
    clear_global_assignments(pool).await?;
    let profile = seed_node_profile(pool, &format!("{prefix}-profile")).await?;
    let created = monitoring_persistence::create_target_rule(
        pool,
        &rule(json!({"kind": ["device"]})),
        false,
        std::slice::from_ref(&profile),
    )
    .await?;

    let filters = DiscoveryHostFilters {
        host_id: Some(device_id),
        fetch_limit: 1,
        ..DiscoveryHostFilters::default()
    };
    let hosts = fetch_discovery_hosts(&state.repositories.discovery, &filters, None).await?;
    let host = hosts.first().ok_or("discovered host")?;
    let (host_ids, site_ids, tenant_ids, role_ids) = collect_scope_ids(&hosts);
    let scopes = HostScopeIds {
        host_ids: &host_ids,
        site_ids: &site_ids,
        tenant_ids: &tenant_ids,
        role_ids: &role_ids,
    };
    let mut connection = pool.acquire().await?;
    let candidates = monitoring_persistence::fetch_profile_assignment_candidates_for_hosts(
        &mut connection,
        scopes,
    )
    .await?;
    let enabled =
        monitoring_persistence::fetch_profile_assignments_for_hosts(&mut connection, scopes)
            .await?;
    let enriched =
        enrich_hosts_with_monitoring_on(&mut connection, &state.settings.monitoring, hosts.clone())
            .await?;
    drop(connection);

    let rule_candidates = candidates
        .iter()
        .filter(|assignment| assignment.source.is_some())
        .collect::<Vec<_>>();
    assert_eq!(
        rule_candidates.len(),
        1,
        "coverage must see the disabled rule"
    );
    let candidate = rule_candidates[0];
    assert!(!candidate.enabled);
    assert_eq!(candidate.scope_type, "rule");
    assert_eq!(candidate.scope_id, Some(created.id));
    let source = candidate.source.as_ref().ok_or("rule provenance")?;
    assert_eq!(source.rule_id, created.id);
    assert!(profile_assignment_matches_host(host, candidate));
    assert!(
        enabled.iter().all(|assignment| assignment.source.is_none()),
        "a disabled rule supplies no enabled item"
    );
    assert!(
        scrape_named(&enriched[0], &format!("{prefix}-profile")).is_none(),
        "the render path agrees with the enabled resolution"
    );

    let evidence = vec![CoverageHostEvidence {
        host_id: device_id,
        host_name: device_name,
        kind: host.kind.clone(),
        status: host.status.clone(),
        filtered_reason: None,
        matching_assignment_ids: vec![candidate.id],
        enabled_assignment_ids: Vec::new(),
        target_block: None,
        targets: Vec::new(),
    }];
    let infos = vec![CoverageAssignmentInfo {
        assignment_id: candidate.id,
        name: Some(candidate.profile_name.clone()),
        profile_slug: candidate.profile_slug.clone(),
        scope_type: candidate.scope_type.clone(),
        scope_id: candidate.scope_id,
    }];
    let coverage = build_coverage(&evidence, &infos);
    assert_eq!(coverage.hosts[0].state, CoverageState::NoScrape);
    assert_eq!(
        coverage.hosts[0].reason,
        Some(CoverageReason::DisabledAssignment)
    );
    assert_eq!(coverage.assignments[0].matched_hosts, 1);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Rule resolution uses the caller's connection and transaction snapshot.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rules_resolve_in_the_callers_transaction_snapshot() -> TestResult {
    let harness = isolated_app::harness("pip249_snapshot", 14).await?;
    let state = &harness.state;
    let pool = &state.db_pool;
    let prefix = format!("pip249-snapshot-{}", common::unique_suffix());
    let (device_id, _) = common::seed_device(pool, &prefix).await?;
    clear_global_assignments(pool).await?;
    let profile = seed_node_profile(pool, &format!("{prefix}-profile")).await?;

    let filters = DiscoveryHostFilters {
        host_id: Some(device_id),
        fetch_limit: 1,
        ..DiscoveryHostFilters::default()
    };
    let hosts = fetch_discovery_hosts(&state.repositories.discovery, &filters, None).await?;
    let (host_ids, site_ids, tenant_ids, role_ids) = collect_scope_ids(&hosts);
    let scopes = HostScopeIds {
        host_ids: &host_ids,
        site_ids: &site_ids,
        tenant_ids: &tenant_ids,
        role_ids: &role_ids,
    };

    let mut transaction = pool.begin().await?;
    let rule_id: Uuid = sqlx::query_scalar(
        "INSERT INTO monitoring_target_rule (match, enabled) VALUES ($1, true) RETURNING id",
    )
    .bind(json!({"kind": ["device"]}))
    .fetch_one(&mut *transaction)
    .await?;
    sqlx::query("INSERT INTO monitoring_target_rule_profile (rule_id, profile_id) VALUES ($1, $2)")
        .bind(rule_id)
        .bind(profile)
        .execute(&mut *transaction)
        .await?;
    let inside =
        monitoring_persistence::fetch_profile_assignments_for_hosts(&mut *transaction, scopes)
            .await?;
    assert!(
        inside.iter().any(|assignment| assignment
            .source
            .as_ref()
            .is_some_and(|source| source.rule_id == rule_id)),
        "the uncommitted rule must be visible on the caller's transaction"
    );
    transaction.rollback().await?;

    let mut connection = pool.acquire().await?;
    let outside =
        monitoring_persistence::fetch_profile_assignments_for_hosts(&mut *connection, scopes)
            .await?;
    drop(connection);
    assert!(
        outside.iter().all(|assignment| assignment.source.is_none()),
        "a rolled-back rule must not be resolved from another connection"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The rule-source budget refuses the whole read instead of truncating it.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rule_source_budget_refuses_the_whole_read() -> TestResult {
    let harness = isolated_app::harness("pip249_budget", 15).await?;
    let state = &harness.state;
    let pool = &state.db_pool;
    let prefix = format!("pip249-budget-{}", common::unique_suffix());
    let (device_id, _) = common::seed_device(pool, &prefix).await?;
    clear_global_assignments(pool).await?;
    let profile = seed_node_profile(pool, &format!("{prefix}-profile")).await?;

    let filters = DiscoveryHostFilters {
        host_id: Some(device_id),
        fetch_limit: 1,
        ..DiscoveryHostFilters::default()
    };
    let hosts = fetch_discovery_hosts(&state.repositories.discovery, &filters, None).await?;
    let (host_ids, site_ids, tenant_ids, role_ids) = collect_scope_ids(&hosts);
    let scopes = HostScopeIds {
        host_ids: &host_ids,
        site_ids: &site_ids,
        tenant_ids: &tenant_ids,
        role_ids: &role_ids,
    };

    let mut connection = pool.acquire().await?;
    sqlx::query("INSERT INTO monitoring_target_rule (match, enabled) SELECT '{}'::jsonb, true FROM generate_series(1, 512)")
        .execute(&mut *connection)
        .await?;
    sqlx::query("INSERT INTO monitoring_target_rule_profile (rule_id, profile_id) SELECT id, $1 FROM monitoring_target_rule")
        .bind(profile)
        .execute(&mut *connection)
        .await?;
    let at_budget =
        monitoring_persistence::fetch_profile_assignments_for_hosts(&mut *connection, scopes)
            .await?;
    assert_eq!(
        at_budget
            .iter()
            .filter(|assignment| assignment.source.is_some())
            .count(),
        512,
        "512 rule rows are inside the budget"
    );

    let overflow_rule: Uuid = sqlx::query_scalar(
        "INSERT INTO monitoring_target_rule (match, enabled) VALUES ('{}'::jsonb, true) RETURNING id",
    )
    .fetch_one(&mut *connection)
    .await?;
    sqlx::query("INSERT INTO monitoring_target_rule_profile (rule_id, profile_id) VALUES ($1, $2)")
        .bind(overflow_rule)
        .bind(profile)
        .execute(&mut *connection)
        .await?;

    let error =
        monitoring_persistence::fetch_profile_assignments_for_hosts(&mut *connection, scopes)
            .await
            .err()
            .ok_or("513 rule rows must refuse the read")?;
    assert!(
        matches!(&error, AppError::Validation(message) if message == "monitoring target rule resolution budget exceeded"),
        "{error}"
    );
    let candidate_error = monitoring_persistence::fetch_profile_assignment_candidates_for_hosts(
        &mut *connection,
        scopes,
    )
    .await
    .err()
    .ok_or("the candidate read must refuse the same overflow")?;
    assert!(
        matches!(&candidate_error, AppError::Validation(message) if message == "monitoring target rule resolution budget exceeded"),
        "{candidate_error}"
    );
    drop(connection);

    isolated_app::shutdown(harness).await?;
    Ok(())
}
