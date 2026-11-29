//! Discovery callbacks and service discovery through the real router and database.

use super::{common, isolated_app, project_workspace};
use axum::{Router, http::StatusCode};
use piping_backend::app::AppState;
use piping_backend::contexts::playbooks::application::{CreateArtifactInput, CreateJobTokenInput};
use piping_backend::contexts::playbooks::domain::{
    InventorySelection, JobTokenAudience, ResolvedTarget,
};
use piping_inventory_domain::access_control::domain::{Action, ResourceType};
use piping_monitoring::application::exporter_discovery::DISCOVERY_MAX_RAW_LISTENER_LINES;
use serde_json::{Value, json};
use uuid::Uuid;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
const REPORT: &str = "/api/v1/monitoring/discovery/report";
const SD_TOKEN: &str = "synthetic-pip567-sd-token";

async fn mint(
    state: &AppState,
    run_id: Uuid,
    audience: JobTokenAudience,
    scopes: &[&str],
) -> Result<(Uuid, String)> {
    let created = state
        .services
        .playbooks
        .create_job_token(
            CreateJobTokenInput {
                run_id,
                expires_in_seconds: Some(3600),
                scopes: Some(scopes.iter().map(|scope| (*scope).to_string()).collect()),
                audience,
                metadata: None,
            },
            chrono::Utc::now(),
        )
        .await?;
    Ok((created.token.id, created.raw_token))
}

fn artifact() -> CreateArtifactInput {
    CreateArtifactInput {
        artifact_type: "test-result".into(),
        name: "audience-check".into(),
        content_type: Some("application/json".into()),
        content_json: Some(json!({"ok": true})),
        content_text: None,
    }
}

async fn run(
    state: &AppState,
    host: Uuid,
    name: &str,
    options: Value,
) -> Result<(Uuid, Uuid, Uuid, String)> {
    let pool = &state.db_pool;
    let workspace = project_workspace::seed_workspace(
        pool,
        InventorySelection::Native {
            sources: vec!["inventory.yml".into()],
            ssh_record_id: None,
        },
    )
    .await?;
    let group = Uuid::now_v7();
    let run = Uuid::now_v7();
    let target = host;
    let owner: Uuid = sqlx::query_scalar("SELECT id FROM identity_user WHERE username = $1")
        .bind(common::TEST_ADMIN_USERNAME)
        .fetch_one(pool)
        .await?;
    let mut launch = workspace.launch_spec(vec![ResolvedTarget {
        hostname: name.to_string(),
        target_id: Some(target),
        source_id: Some(host),
    }]);
    let options: piping_monitoring::application::exporter_discovery::CollectionOptions =
        serde_json::from_value(options)?;
    launch.options.extra_vars = json!({
        "piping_discovery_host_inspection": true,
        "piping_discovery_endpoint_probe": true,
        "piping_discovery_detect_exporter_type": options.detect_exporter_type,
        "piping_discovery_labels": options.labels,
        "piping_discovery_excluded_hosts": [],
        "piping_discovery_excluded_ports": [],
        "piping_discovery_extra_endpoints": options.extra_endpoints,
        "piping_discovery_probe_timeout_ms": options.probe_timeout_ms,
        "piping_discovery_probe_concurrency": options.probe_concurrency,
        "piping_discovery_max_endpoints_per_host": options.max_endpoints_per_host,
        "piping_discovery_absence_policy": options.absence_policy,
        "piping_discovery_absence_confirm_runs": options.absence_confirm_runs,
        "piping_discovery_restore_on_reappearance": options.restore_on_reappearance
    });
    sqlx::query("INSERT INTO playbook_run_group(id,template_id,launch_spec,requested_by_user_id,trigger_kind,status,total_runs) VALUES ($1,$2,$3,$4,'manual','running',1)")
        .bind(group).bind(workspace.template.id).bind(serde_json::to_value(launch)?).bind(owner).execute(pool).await?;
    sqlx::query("INSERT INTO playbook_run(id,run_group_id,hostname,target_kind,target_id,source_kind,source_id,status,started_at) VALUES ($1,$2,$3,'connection_target',$4,'virtual_machine',$5,'running',now())")
        .bind(run).bind(group).bind(name).bind(target).bind(host).execute(pool).await?;
    let created = state
        .services
        .playbooks
        .create_job_token(
            CreateJobTokenInput {
                run_id: run,
                expires_in_seconds: Some(3600),
                scopes: Some(vec!["artifact:create".into()]),
                audience: JobTokenAudience::Sandbox,
                metadata: None,
            },
            chrono::Utc::now(),
        )
        .await?;
    Ok((run, group, target, created.raw_token))
}

fn collection(
    run: Uuid,
    group: Uuid,
    target: Uuid,
    host: Uuid,
    name: &str,
    second: u32,
    listeners: &str,
) -> Value {
    json!({
        "schema_version": 1, "run_id": run, "run_group_id": group,
        "connection_target_id": target, "host_id": host, "host_name": name,
        "source_kind": "virtual_machine", "platform": "linux",
        "started_at": format!("2026-11-10T00:00:{second:02}Z"),
        "finished_at": format!("2026-11-10T00:00:{second:02}Z"),
        "sources": {"host_inspection": true, "endpoint_probe": false},
        "coverage": {"listeners":"complete", "services":"complete", "processes":"complete", "containers":"not_installed", "listener_owners":"complete"},
        "raw": {"listeners": listeners, "services":"", "processes":"", "containers":""}
    })
}

async fn admin_create(app: &Router, cookie: &str, path: &str, body: &Value) -> Result<Value> {
    let (status, response) =
        common::request(app, "POST", path, Some(&body.to_string()), Some(cookie)).await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{path}: {}",
        String::from_utf8_lossy(&response)
    );
    Ok(serde_json::from_slice(&response)?)
}

async fn assert_discovery_token_cannot_manage_monitoring(
    harness: &isolated_app::Harness,
    token: &str,
    host: Uuid,
) -> Result {
    let app = &harness.app;
    let cookie = &harness.cookie;
    let pool = &harness.state.db_pool;
    let root = "/api/v1/monitoring";
    let fixture_profile = admin_create(
        app,
        cookie,
        &format!("{root}/profiles"),
        &json!({
            "name":"scope fixture", "slug":"scope-fixture", "items":[]
        }),
    )
    .await?;
    let fixture_query = admin_create(app, cookie, &format!("{root}/query-sources"), &json!({
        "name":"scope query fixture", "slug":"scope-query-fixture", "source_type":"prometheus",
        "query_url":"https://query.example.test/api/v1/query", "timeout_ms":3000, "options":{}, "enabled":true
    })).await?;
    let fixture_alert = admin_create(app, cookie, &format!("{root}/alert-sources"), &json!({
        "name":"scope alert fixture", "source_type":"alertmanager",
        "query_url":"https://alert.example.test/api/v2/alerts", "timeout_ms":3000, "options":{}, "enabled":true
    })).await?;
    let cases = vec![
        (
            "exporters",
            "monitoring_exporter",
            json!({"name":"scope exporter","slug":"scope-exporter"}),
            json!({"name":"scope exporter second","slug":"scope-exporter-second"}),
            json!({"name":"scope exporter updated","slug":"scope-exporter","default_port":9200}),
        ),
        (
            "profiles",
            "monitoring_profile",
            json!({"name":"scope profile","slug":"scope-profile","items":[]}),
            json!({"name":"scope profile second","slug":"scope-profile-second","items":[]}),
            json!({"name":"scope profile updated","slug":"scope-profile","items":[]}),
        ),
        (
            "query-sources",
            "monitoring_query_source",
            json!({"name":"scope query","slug":"scope-query","source_type":"prometheus","query_url":"https://query.example.test/api/v1/query","timeout_ms":3000,"options":{},"enabled":true}),
            json!({"name":"scope query second","slug":"scope-query-second","source_type":"prometheus","query_url":"https://query.example.test/api/v1/query","timeout_ms":3000,"options":{},"enabled":true}),
            json!({"name":"scope query updated","slug":"scope-query","source_type":"prometheus","query_url":"https://query.example.test/api/v1/query","timeout_ms":5000,"options":{},"enabled":false}),
        ),
        (
            "alert-sources",
            "monitoring_alert_source",
            json!({"name":"scope alert","source_type":"alertmanager","query_url":"https://alert.example.test/api/v2/alerts","timeout_ms":3000,"options":{},"enabled":true}),
            json!({"name":"scope alert second","source_type":"alertmanager","query_url":"https://alert.example.test/api/v2/alerts","timeout_ms":3000,"options":{},"enabled":true}),
            json!({"name":"scope alert updated","source_type":"alertmanager","query_url":"https://alert.example.test/api/v2/alerts","timeout_ms":5000,"options":{},"enabled":false}),
        ),
        (
            "profile-assignments",
            "monitoring_profile_assignment",
            json!({"profile_id":fixture_profile["id"],"scope_type":"global","weight":1,"enabled":true}),
            json!({"profile_id":fixture_profile["id"],"scope_type":"connection_target","scope_id":host,"weight":1,"enabled":true}),
            json!({"profile_id":fixture_profile["id"],"scope_type":"global","weight":2,"enabled":false}),
        ),
        (
            "query-source-assignments",
            "monitoring_query_source_assignment",
            json!({"query_source_id":fixture_query["id"],"scope_type":"global","weight":1,"enabled":true,"options":{}}),
            json!({"query_source_id":fixture_query["id"],"scope_type":"connection_target","scope_id":host,"weight":1,"enabled":true,"options":{}}),
            json!({"query_source_id":fixture_query["id"],"scope_type":"global","weight":2,"enabled":false,"options":{}}),
        ),
        (
            "alert-source-assignments",
            "monitoring_alert_source_assignment",
            json!({"alert_source_id":fixture_alert["id"],"scope_type":"global","weight":1,"enabled":true}),
            json!({"alert_source_id":fixture_alert["id"],"scope_type":"connection_target","scope_id":host,"weight":1,"enabled":true}),
            json!({"alert_source_id":fixture_alert["id"],"scope_type":"global","weight":2,"enabled":false}),
        ),
    ];
    for (route, table, seed, create, update) in cases {
        let path = format!("{root}/{route}");
        let row = admin_create(app, cookie, &path, &seed).await?;
        let id = Uuid::parse_str(row["id"].as_str().ok_or("fixture id")?)?;
        let item = format!("{path}/{id}");
        let snapshot = match table {
            "monitoring_exporter" => "SELECT to_jsonb(t) FROM monitoring_exporter t ORDER BY id",
            "monitoring_profile" => "SELECT to_jsonb(t) FROM monitoring_profile t ORDER BY id",
            "monitoring_query_source" => {
                "SELECT to_jsonb(t) FROM monitoring_query_source t ORDER BY id"
            }
            "monitoring_alert_source" => {
                "SELECT to_jsonb(t) FROM monitoring_alert_source t ORDER BY id"
            }
            "monitoring_profile_assignment" => {
                "SELECT to_jsonb(t) FROM monitoring_profile_assignment t ORDER BY id"
            }
            "monitoring_query_source_assignment" => {
                "SELECT to_jsonb(t) FROM monitoring_query_source_assignment t ORDER BY id"
            }
            "monitoring_alert_source_assignment" => {
                "SELECT to_jsonb(t) FROM monitoring_alert_source_assignment t ORDER BY id"
            }
            _ => return Err("unknown monitoring fixture table".into()),
        };
        let before: Vec<Value> = sqlx::query_scalar(snapshot).fetch_all(pool).await?;
        for (method, uri, payload) in [
            ("GET", path.as_str(), None),
            ("POST", path.as_str(), Some(create.to_string())),
            ("PUT", item.as_str(), Some(update.to_string())),
            ("DELETE", item.as_str(), None),
        ] {
            let (status, response) =
                common::request_with_auth(app, method, uri, payload.as_deref(), None, Some(token))
                    .await?;
            assert!(
                matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
                "{method} {uri}: {status} {}",
                String::from_utf8_lossy(&response)
            );
            let after: Vec<Value> = sqlx::query_scalar(snapshot).fetch_all(pool).await?;
            assert_eq!(before, after, "{method} {uri} changed {table}");
        }
        let control = admin_create(app, cookie, &path, &create).await?;
        let control_id = control["id"].as_str().ok_or("control id")?;
        let (status, response) =
            common::request(app, "PUT", &item, Some(&update.to_string()), Some(cookie)).await?;
        assert_eq!(
            status,
            StatusCode::OK,
            "PUT {item}: {}",
            String::from_utf8_lossy(&response)
        );
        for uri in [format!("{path}/{control_id}"), item] {
            let (status, response) =
                common::request(app, "DELETE", &uri, None, Some(cookie)).await?;
            assert_eq!(
                status,
                StatusCode::NO_CONTENT,
                "DELETE {uri}: {}",
                String::from_utf8_lossy(&response)
            );
        }
    }
    Ok(())
}

async fn post(app: &Router, token: Option<&str>, body: &Value) -> Result<(StatusCode, Value)> {
    let (status, bytes) =
        common::request_with_auth(app, "POST", REPORT, Some(&body.to_string()), None, token)
            .await?;
    Ok((status, serde_json::from_slice(&bytes)?))
}

async fn sd(app: &Router) -> Result<Value> {
    let (status, bytes) = common::request_with_auth(
        app,
        "GET",
        "/api/v1/monitoring/sd",
        None,
        None,
        Some(SD_TOKEN),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    Ok(serde_json::from_slice(&bytes)?)
}

async fn assert_owner_sees_vm(app: &Router, cookie: &str, host: Uuid) -> Result {
    let (status, bytes) = common::request(
        app,
        "GET",
        &format!("/api/v1/inventory/virtual_machines/{host}"),
        None,
        Some(cookie),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "VM detail: {}",
        String::from_utf8_lossy(&bytes)
    );
    let vm: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(vm["id"], json!(host));
    Ok(())
}

fn target_count(groups: &Value, target: &str) -> Result<usize> {
    let groups = groups.as_array().ok_or("SD groups array")?;
    Ok(groups
        .iter()
        .filter_map(|group| group["targets"].as_array())
        .flat_map(|targets| targets.iter())
        .filter(|value| value.as_str() == Some(target))
        .count())
}

fn canonical_sd(groups: &Value) -> Result<Vec<String>> {
    let mut groups = groups.as_array().ok_or("SD groups array")?.clone();
    for group in &mut groups {
        let targets = group["targets"].as_array_mut().ok_or("SD targets array")?;
        if !targets.iter().all(Value::is_string) {
            return Err("SD target must be a string".into());
        }
        targets.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
    }
    let mut groups = groups
        .iter()
        .map(serde_json::to_string)
        .collect::<std::result::Result<Vec<_>, _>>()?;
    groups.sort();
    Ok(groups)
}

fn target_has_label(groups: &Value, target: &str, key: &str, expected: &str) -> Result<bool> {
    let groups = groups.as_array().ok_or("SD groups array")?;
    Ok(groups.iter().any(|group| {
        group["targets"]
            .as_array()
            .is_some_and(|targets| targets.iter().any(|value| value.as_str() == Some(target)))
            && group["labels"][key].as_str() == Some(expected)
    }))
}

async fn fresh_report(
    harness: &isolated_app::Harness,
    host: Uuid,
    name: &str,
    second: u32,
    listeners: &str,
    options: Value,
    coverage: Option<&str>,
) -> Result<Value> {
    let (run, group, target, token) = run(&harness.state, host, name, options.clone()).await?;
    let mut body = collection(run, group, target, host, name, second, listeners);
    body["options"] = options;
    if let Some(value) = coverage {
        body["coverage"]["listeners"] = json!(value);
    }
    let (status, response) = post(&harness.app, Some(&token), &body).await?;
    assert_eq!(status, StatusCode::CREATED, "{response}");
    Ok(response)
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vm_discovery_reaches_sd_and_checks_run_binding() -> Result {
    let mut harness = isolated_app::harness("pip567_discovery", 6).await?;
    let mut settings = (*harness.state.settings).clone();
    settings.monitoring.sd_token = Some(SD_TOKEN.to_string());
    settings.monitoring.sd_public_enabled = false;
    harness.state.settings = std::sync::Arc::new(settings);
    harness.app = piping_backend::app::build_router(harness.state.clone());
    let (status, _) =
        common::request(&harness.app, "GET", "/api/v1/monitoring/sd", None, None).await?;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "SD must not be public");
    let pool = &harness.state.db_pool;
    let (device, _) = common::seed_device(pool, "pip567").await?;
    let (site, role): (Uuid, Uuid) =
        sqlx::query_as("SELECT site_id, role_id FROM dcim_device WHERE id=$1")
            .bind(device)
            .fetch_one(pool)
            .await?;
    let host = Uuid::now_v7();
    let name = format!("pip567-{}", host.simple());
    sqlx::query("INSERT INTO virtualization_virtualmachine (id,custom_field_data,name,status,comments,description,interface_count,virtual_disk_count,serial,start_on_boot,site_id,role_id) VALUES ($1,'{}',$2,'active','','',0,0,'','',$3,$4)")
        .bind(host).bind(&name).bind(site).bind(role).execute(pool).await?;
    let address = "192.0.2.10";
    let primary_id = Uuid::now_v7();
    sqlx::query("INSERT INTO ipam_ipaddress(id,custom_field_data,address,status,dns_name,description,comments) VALUES ($1,'{}',$2::inet,'active','','','')")
        .bind(primary_id).bind(format!("{address}/32")).execute(pool).await?;
    sqlx::query("UPDATE virtualization_virtualmachine SET primary_ip4_id=$2 WHERE id=$1")
        .bind(host)
        .bind(primary_id)
        .execute(pool)
        .await?;
    // The migrated built-in global node assignment covers 9100 on every host.
    // Disable only this known seed in the disposable test database.
    let disabled_seed = sqlx::query("UPDATE monitoring_profile_assignment SET enabled=false WHERE id=$1 AND scope_type='global' AND enabled")
        .bind(Uuid::parse_str("019ee0e0-69fb-795f-9bc3-4f26240efac1")?)
        .execute(pool).await?;
    assert_eq!(
        disabled_seed.rows_affected(),
        1,
        "migrated default node assignment"
    );
    let exporter: Uuid =
        sqlx::query_scalar("SELECT id FROM monitoring_exporter WHERE exporter_type='node' LIMIT 1")
            .fetch_one(pool)
            .await?;
    let profile: Uuid = sqlx::query_scalar(
        "INSERT INTO monitoring_profile(name,slug) VALUES ('manual','pip567-manual') RETURNING id",
    )
    .fetch_one(pool)
    .await?;
    sqlx::query("INSERT INTO monitoring_profile_item(profile_id,exporter_id,job,scheme,port,metrics_path,labels,enabled,sort_order) VALUES ($1,$2,'manual-job','http',9300,'/metrics','{\"team\":\"manual\"}',true,0)")
        .bind(profile).bind(exporter).execute(pool).await?;
    sqlx::query("INSERT INTO monitoring_profile_assignment(profile_id,scope_type,scope_id,weight,enabled,target) VALUES ($1,'connection_target',$2,0,true,NULL)")
        .bind(profile).bind(host).execute(pool).await?;
    let (run_id, group, target, token) = run(&harness.state, host, &name, json!({})).await?;
    let listener =
        r#"tcp LISTEN 0 4096 0.0.0.0:9100 0.0.0.0:* users:(("node_exporter",pid=1,fd=3))"#;
    let mut body = collection(run_id, group, target, host, &name, 1, listener);
    body["raw"]["listeners"] = json!(format!(
        "{listener}\ntcp LISTEN 0 128 0.0.0.0:9400 0.0.0.0:* users:((\"unknown --token=synthetic-argv-secret\",pid=2,fd=3))"
    ));
    body["raw"]["processes"] = json!("node_exporter --token=synthetic-argv-secret");
    body["raw"]["environment"] = json!("synthetic-environment-secret");
    body["raw"]["private_key"] = json!("synthetic-private-key");
    assert_eq!(
        post(&harness.app, None, &body).await?.0,
        StatusCode::UNAUTHORIZED
    );
    for field in ["run_id", "run_group_id", "connection_target_id", "host_id"] {
        let mut foreign = body.clone();
        foreign[field] = json!(Uuid::now_v7());
        assert_eq!(
            post(&harness.app, Some(&token), &foreign).await?.0,
            StatusCode::FORBIDDEN,
            "foreign {field}"
        );
    }
    let (_, supervisor) = mint(
        &harness.state,
        run_id,
        JobTokenAudience::Supervisor,
        &["artifact:create"],
    )
    .await?;
    assert_eq!(
        post(&harness.app, Some(&supervisor), &body).await?.0,
        StatusCode::UNAUTHORIZED,
        "supervisor cannot submit discovery"
    );
    let (_, sandbox_callbacks) = mint(
        &harness.state,
        run_id,
        JobTokenAudience::Sandbox,
        &["artifact:create", "event:append", "status:update"],
    )
    .await?;
    let artifact_payload = json!({"artifact_type":"test-result", "name":"audience-check", "content_type":"application/json", "content_json":{"ok":true}}).to_string();
    let event_payload = json!({"event_kind":"system", "event_type":"audience-check"}).to_string();
    let completion_payload =
        json!({"lease_owner":"fixture", "status":"succeeded", "exit_code":0}).to_string();
    for (suffix, payload) in [
        ("artifacts", &artifact_payload),
        ("events", &event_payload),
        ("completion", &completion_payload),
    ] {
        let uri = format!("/api/v1/playbooks/runs/{run_id}/{suffix}");
        let (status, _) = common::request_with_auth(
            &harness.app,
            "POST",
            &uri,
            Some(payload),
            None,
            Some(&sandbox_callbacks),
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "sandbox cannot call {suffix}"
        );
    }
    let uri = format!("/api/v1/playbooks/runs/{run_id}/artifacts");
    let (status, response) = common::request_with_auth(
        &harness.app,
        "POST",
        &uri,
        Some(&artifact_payload),
        None,
        Some(&supervisor),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "supervisor artifact: {}",
        String::from_utf8_lossy(&response)
    );
    let (status, result) = post(&harness.app, Some(&token), &body).await?;
    assert_eq!(status, StatusCode::CREATED, "{result}");
    assert_discovery_token_cannot_manage_monitoring(&harness, &token, host).await?;
    assert_eq!(result["reconcile"]["created"], 1, "{result}");
    assert!(
        result["report"]["endpoints"]
            .as_array()
            .is_some_and(|items| items
                .iter()
                .any(|item| item["endpoint"]["address"] == address
                    && item["endpoint"]["port"] == 9100
                    && item["status"] == "confirmed_discovered"
                    && item["exporter_type"] == "node")),
        "expected typed discovered endpoint: {result}"
    );
    let report_id = Uuid::parse_str(result["artifact_id"].as_str().ok_or("report artifact id")?)?;
    let artifact_run: Uuid = sqlx::query_scalar("SELECT run_id FROM playbook_artifact WHERE id=$1 AND artifact_type='exporter-discovery-report'")
        .bind(report_id).fetch_one(pool).await?;
    assert_eq!(artifact_run, run_id);
    let stored_report: Value =
        sqlx::query_scalar("SELECT content_json FROM playbook_artifact WHERE id=$1 AND run_id=$2")
            .bind(report_id)
            .bind(run_id)
            .fetch_one(pool)
            .await?;
    let serialized = stored_report.to_string();
    for marker in [
        "synthetic-argv-secret",
        "synthetic-environment-secret",
        "synthetic-private-key",
    ] {
        assert!(!serialized.contains(marker));
    }
    assert!(
        stored_report["endpoints"]
            .as_array()
            .is_some_and(
                |items| items.iter().any(|item| item["endpoint"]["port"] == 9400
                    && item["status"] == "unverified"
                    && item["proof"]["listener"].is_object()
                    && item["proof"]["owner"].is_null())
            )
    );
    let first = sd(&harness.app).await?;
    assert!(
        target_count(&first, &format!("{address}:9100"))? == 1
            && target_has_label(
                &first,
                &format!("{address}:9100"),
                "piping_host_name",
                &name
            )?,
        "{first}"
    );
    let (status, replay_report) = post(&harness.app, Some(&token), &body).await?;
    assert_eq!(status, StatusCode::CREATED, "{replay_report}");
    let replay = sd(&harness.app).await?;
    assert_eq!(
        target_count(&replay, &format!("{address}:9100"))?,
        1,
        "SD={replay} report={replay_report}"
    );
    let changed_listener = listener.replace(":9100", ":9200");
    let changed_report =
        fresh_report(&harness, host, &name, 3, &changed_listener, json!({}), None).await?;
    let changed_sd = sd(&harness.app).await?.to_string();
    assert!(
        changed_sd.contains(&format!("{address}:9200")),
        "SD={changed_sd} report={changed_report}"
    );
    assert!(
        changed_sd.contains(&format!("{address}:9100")),
        "manual absence retains the original target: SD={changed_sd} report={changed_report}"
    );
    let (_, stale) = post(&harness.app, Some(&token), &body).await?;
    assert_eq!(stale["reconcile"]["stale"], true, "{stale}");
    assert!(
        sd(&harness.app)
            .await?
            .to_string()
            .contains(&format!("{address}:9200"))
    );
    let automatic = json!({"absence_policy":"automatic", "absence_confirm_runs":2, "restore_on_reappearance":false});
    let present = &changed_listener;
    let partial = fresh_report(
        &harness,
        host,
        &name,
        4,
        present,
        automatic.clone(),
        Some("partial"),
    )
    .await?;
    assert_eq!(partial["reconcile"]["disabled"], 0, "{partial}");
    let first_absence =
        fresh_report(&harness, host, &name, 5, present, automatic.clone(), None).await?;
    assert_eq!(first_absence["reconcile"]["disabled"], 0, "{first_absence}");
    let error = fresh_report(
        &harness,
        host,
        &name,
        6,
        "unparseable listener",
        automatic.clone(),
        None,
    )
    .await?;
    assert_eq!(error["reconcile"]["disabled"], 0, "{error}");
    let truncated_lines = format!("{present}\n").repeat(DISCOVERY_MAX_RAW_LISTENER_LINES);
    let truncated = fresh_report(
        &harness,
        host,
        &name,
        7,
        &truncated_lines,
        automatic.clone(),
        None,
    )
    .await?;
    assert_eq!(truncated["reconcile"]["disabled"], 0, "{truncated}");
    assert!(
        truncated["report"]["endpoints"]
            .as_array()
            .is_some_and(
                |items| items.iter().any(|item| item["endpoint"]["port"] == 9100
                    && item["status"] == "error"
                    && item["reason"] == "partial_inspection")
            ),
        "truncated listener evidence must report partial inspection: {truncated}"
    );
    let first_absence =
        fresh_report(&harness, host, &name, 8, present, automatic.clone(), None).await?;
    assert_eq!(first_absence["reconcile"]["disabled"], 0, "{first_absence}");
    let second_absence =
        fresh_report(&harness, host, &name, 9, present, automatic.clone(), None).await?;
    assert_eq!(
        second_absence["reconcile"]["disabled"], 1,
        "{second_absence}"
    );
    let after_disable = sd(&harness.app).await?;
    assert!(
        target_count(&after_disable, &format!("{address}:9100"))? == 0,
        "{after_disable}"
    );
    assert!(
        target_has_label(&after_disable, &format!("{address}:9300"), "team", "manual")?
            && target_has_label(
                &after_disable,
                &format!("{address}:9300"),
                "job",
                "manual-job"
            )?,
        "{after_disable}"
    );
    fresh_report(&harness, host, &name, 10, listener, automatic.clone(), None).await?;
    assert!(
        !sd(&harness.app)
            .await?
            .to_string()
            .contains(&format!("{address}:9100"))
    );
    fresh_report(&harness, host, &name, 11, listener, json!({}), None).await?;
    assert!(
        !sd(&harness.app)
            .await?
            .to_string()
            .contains(&format!("{address}:9100"))
    );
    let restore = json!({"absence_policy":"automatic", "absence_confirm_runs":2, "restore_on_reappearance":true});
    fresh_report(&harness, host, &name, 12, listener, restore, None).await?;
    let restored = sd(&harness.app).await?;
    assert!(
        target_count(&restored, &format!("{address}:9100"))? == 1
            && target_has_label(&restored, &format!("{address}:9300"), "team", "manual")?
            && target_has_label(&restored, &format!("{address}:9300"), "job", "manual-job")?,
        "{restored}"
    );

    // A different host has a manual node item on the exact discovered endpoint.
    let manual_host = Uuid::now_v7();
    let manual_name = format!("pip567-manual-{}", manual_host.simple());
    let manual_ip = Uuid::now_v7();
    sqlx::query("INSERT INTO ipam_ipaddress(id,custom_field_data,address,status,dns_name,description,comments) VALUES ($1,'{}','192.0.2.11/32'::inet,'active','','','')")
        .bind(manual_ip).execute(pool).await?;
    sqlx::query("INSERT INTO virtualization_virtualmachine (id,custom_field_data,name,status,comments,description,interface_count,virtual_disk_count,serial,start_on_boot,site_id,role_id,primary_ip4_id) VALUES ($1,'{}',$2,'active','','',0,0,'','',$3,$4,$5)")
        .bind(manual_host).bind(&manual_name).bind(site).bind(role).bind(manual_ip).execute(pool).await?;
    let node_exporter: Uuid =
        sqlx::query_scalar("SELECT id FROM monitoring_exporter WHERE exporter_type='node' LIMIT 1")
            .fetch_one(pool)
            .await?;
    let node_profile: Uuid = sqlx::query_scalar("INSERT INTO monitoring_profile(name,slug) VALUES ('manual node','pip567-manual-node') RETURNING id")
        .fetch_one(pool).await?;
    sqlx::query("INSERT INTO monitoring_profile_item(profile_id,exporter_id,job,scheme,port,metrics_path,labels,enabled,sort_order) VALUES ($1,$2,'manual-node','http',9100,'/metrics','{\"team\":\"manual-node\"}',true,0)")
        .bind(node_profile).bind(node_exporter).execute(pool).await?;
    sqlx::query("INSERT INTO monitoring_profile_assignment(profile_id,scope_type,scope_id,weight,enabled,target) VALUES ($1,'connection_target',$2,0,true,NULL)")
        .bind(node_profile).bind(manual_host).execute(pool).await?;
    let manual_policy = json!({"absence_policy":"automatic", "absence_confirm_runs":1, "restore_on_reappearance":true});
    let manual_report = fresh_report(
        &harness,
        manual_host,
        &manual_name,
        1,
        listener,
        manual_policy.clone(),
        None,
    )
    .await?;
    assert_eq!(
        manual_report["reconcile"]["confirmed"], 1,
        "{manual_report}"
    );
    assert_eq!(
        manual_report["reconcile"]["manual_preserved"], 1,
        "{manual_report}"
    );
    assert_eq!(manual_report["reconcile"]["created"], 0, "{manual_report}");
    assert_eq!(manual_report["reconcile"]["updated"], 0, "{manual_report}");
    let absent_manual = fresh_report(
        &harness,
        manual_host,
        &manual_name,
        2,
        "",
        manual_policy,
        None,
    )
    .await?;
    assert_eq!(absent_manual["reconcile"]["absent"], 1, "{absent_manual}");
    assert_eq!(absent_manual["reconcile"]["disabled"], 0, "{absent_manual}");
    let source_profiles: i64 =
        sqlx::query_scalar("SELECT count(*) FROM monitoring_profile WHERE slug=$1")
            .bind(
                piping_monitoring::infrastructure::discovery_store::discovery_profile_slug(
                    "virtual_machine",
                    manual_host,
                ),
            )
            .fetch_one(pool)
            .await?;
    assert_eq!(
        source_profiles, 0,
        "manual coverage must not create a discovery profile: {manual_report}"
    );
    let manual_sd = sd(&harness.app).await?;
    assert_eq!(
        target_count(&manual_sd, "192.0.2.11:9100")?,
        1,
        "SD={manual_sd} report={manual_report}"
    );
    assert!(
        target_has_label(&manual_sd, "192.0.2.11:9100", "team", "manual-node")?
            && target_has_label(&manual_sd, "192.0.2.11:9100", "job", "manual-node")?,
        "SD={manual_sd} report={manual_report}"
    );

    // The only network destination is this local, controlled HTTP fixture.
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = server.local_addr()?.port();
    let address_id = Uuid::now_v7();
    sqlx::query("INSERT INTO ipam_ipaddress(id,custom_field_data,address,status,dns_name,description,comments) VALUES ($1,'{}','127.0.0.1/32'::inet,'active','','','')")
        .bind(address_id).execute(pool).await?;
    sqlx::query("UPDATE virtualization_virtualmachine SET primary_ip4_id=$2 WHERE id=$1")
        .bind(host)
        .bind(address_id)
        .execute(pool)
        .await?;
    let local_listener = format!(
        "tcp LISTEN 0 4096 0.0.0.0:{port} 0.0.0.0:* users:((\"node_exporter\",pid=1,fd=3))"
    );
    let local_report =
        fresh_report(&harness, host, &name, 13, &local_listener, json!({}), None).await?;
    assert_eq!(local_report["reconcile"]["created"], 1, "{local_report}");
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM monitoring_profile_item i JOIN monitoring_profile p ON p.id=i.profile_id JOIN monitoring_profile_assignment a ON a.profile_id=p.id WHERE p.slug=$1 AND a.scope_type='connection_target' AND a.scope_id=$2 AND a.enabled AND i.enabled AND i.port=$3")
        .bind(piping_monitoring::infrastructure::discovery_store::discovery_profile_slug("virtual_machine", host))
        .bind(host).bind(i32::from(port)).fetch_one(pool).await?;
    assert_eq!(stored, 1, "local probe target must be persisted");
    assert_eq!(
        target_count(&sd(&harness.app).await?, &format!("127.0.0.1:{port}"))?,
        1
    );
    let (probe_run, probe_group, probe_target, probe_token) = run(
        &harness.state,
        host,
        &name,
        json!({"absence_policy":"automatic", "absence_confirm_runs":1}),
    )
    .await?;
    let mut probe = collection(
        probe_run,
        probe_group,
        probe_target,
        host,
        &name,
        15,
        &local_listener,
    );
    probe["sources"]["endpoint_probe"] = json!(true);
    probe["sources"]["host_inspection"] = json!(false);
    probe["options"] = json!({"absence_policy":"automatic", "absence_confirm_runs":1, "excluded_ports":[9100,9200,9300], "probe_timeout_ms":1000});
    let mut excluded = probe.clone();
    excluded["options"]["excluded_hosts"] = json!([name]);
    let (status, skipped) = post(&harness.app, Some(&probe_token), &excluded).await?;
    assert_eq!(status, StatusCode::CREATED, "{skipped}");
    assert_eq!(skipped["probe_target_count"], 0, "{skipped}");
    let mut skipped_host = probe.clone();
    skipped_host["skipped"] = json!(true);
    let (status, skipped) = post(&harness.app, Some(&probe_token), &skipped_host).await?;
    assert_eq!(status, StatusCode::CREATED, "{skipped}");
    assert_eq!(skipped["probe_target_count"], 0, "{skipped}");
    let (response, responder) = tokio::join!(
        post(&harness.app, Some(&probe_token), &probe),
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut stream, _) = server.accept().await?;
            let mut request = [0_u8; 2048];
            let _ = stream.read(&mut request).await?;
            stream.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await?;
            Ok::<(), std::io::Error>(())
        })
    );
    responder??;
    let (status, refusal) = response?;
    assert_eq!(status, StatusCode::CREATED, "{refusal}");
    assert!(refusal["report"].to_string().contains("503"), "{refusal}");
    assert_eq!(refusal["reconcile"]["disabled"], 0, "{refusal}");
    let observations = refusal["report"]["endpoints"]
        .as_array()
        .ok_or("report endpoints")?;
    assert!(
        observations
            .iter()
            .any(|item| item["source"] == "host_inspection"
                && item["status"] == "skipped"
                && item["reason"] == "source_disabled"),
        "{refusal}"
    );
    assert!(
        observations
            .iter()
            .any(|item| item["source"] == "endpoint_probe"
                && item["provenance"]["observed_from"] == "backend"
                && item["proof"]["connect"]["http_status"] == 503),
        "{refusal}"
    );
    assert!(
        !observations
            .iter()
            .any(|item| item["status"] == "confirmed_absent"),
        "{refusal}"
    );
    assert!(
        sd(&harness.app)
            .await?
            .to_string()
            .contains(&format!("127.0.0.1:{port}"))
    );
    let before_closed = sd(&harness.app).await?;
    drop(server);
    let (closed_run, closed_group, closed_target, closed_token) = run(
        &harness.state,
        host,
        &name,
        json!({"absence_policy":"automatic", "absence_confirm_runs":1}),
    )
    .await?;
    let mut closed_body = collection(
        closed_run,
        closed_group,
        closed_target,
        host,
        &name,
        16,
        &local_listener,
    );
    closed_body["sources"]["endpoint_probe"] = json!(true);
    closed_body["sources"]["host_inspection"] = json!(false);
    closed_body["options"] = probe["options"].clone();
    let (status, closed) = post(&harness.app, Some(&closed_token), &closed_body).await?;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(closed["probe_target_count"], 1);
    assert_eq!(closed["reconcile"]["disabled"], 0);
    let endpoints = closed["report"]["endpoints"]
        .as_array()
        .ok_or("closed report endpoints")?;
    assert!(
        endpoints
            .iter()
            .any(|item| item["source"] == "endpoint_probe"
                && item["endpoint"]["address"] == "127.0.0.1"
                && item["endpoint"]["port"] == port
                && item["status"] == "unreachable"
                && item["reason"] == "connection_refused"
                && item["provenance"]["observed_from"] == "backend")
    );
    assert!(
        !endpoints
            .iter()
            .any(|item| item["status"] == "confirmed_absent")
    );
    let artifact_id = Uuid::parse_str(closed["artifact_id"].as_str().ok_or("closed artifact id")?)?;
    let persisted: Value = sqlx::query_scalar("SELECT content_json FROM playbook_artifact WHERE id=$1 AND run_id=$2 AND artifact_type='exporter-discovery-report'")
        .bind(artifact_id).bind(closed_run).fetch_one(pool).await?;
    assert_eq!(persisted, closed["report"]);
    let persisted_report: piping_monitoring::domain::exporter_discovery::DiscoveryReport =
        serde_json::from_value(persisted)?;
    let identity = persisted_report
        .endpoints
        .iter()
        .find(|item| {
            item.endpoint.port == port
                && item.status
                    == piping_monitoring::domain::exporter_discovery::DiscoveryStatus::Unreachable
        })
        .ok_or("persisted unreachable endpoint")?
        .endpoint
        .clone();
    let counts = piping_monitoring::application::exporter_discovery_reconcile::consecutive_absences(
        &[persisted_report],
        &[identity],
    );
    assert_eq!(counts.values().copied().collect::<Vec<_>>(), vec![0]);
    assert_eq!(
        canonical_sd(&sd(&harness.app).await?)?,
        canonical_sd(&before_closed)?
    );
    let exporter_payload = json!({
        "name":"Sandbox denied exporter", "slug":format!("pip567-denied-{host}"),
        "exporter_type":"node", "default_job":"node", "default_scheme":"http",
        "default_port":9100, "default_metrics_path":"/metrics",
        "default_target_source":"host_address", "labels":{}, "enabled":true
    })
    .to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        "/api/v1/monitoring/exporters",
        Some(&exporter_payload),
        None,
        Some(&token),
    )
    .await?;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, response) = common::request(
        &harness.app,
        "POST",
        "/api/v1/monitoring/exporters",
        Some(&exporter_payload),
        Some(&harness.cookie),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "valid catalog payload: {}",
        String::from_utf8_lossy(&response)
    );
    let assignment = json!({"profile_id":profile,"scope_type":"global"}).to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        "/api/v1/monitoring/profile-assignments",
        Some(&assignment),
        None,
        Some(&token),
    )
    .await?;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, response) = common::request(
        &harness.app,
        "POST",
        "/api/v1/monitoring/profile-assignments",
        Some(&assignment),
        Some(&harness.cookie),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "valid assignment payload: {}",
        String::from_utf8_lossy(&response)
    );

    let owner: Uuid = sqlx::query_scalar("SELECT id FROM identity_user WHERE username=$1")
        .bind(common::TEST_ADMIN_USERNAME)
        .fetch_one(pool)
        .await?;
    let deny_id = Uuid::now_v7();
    sqlx::query("INSERT INTO rbac_policy(id,name,effect,actions,resource_types,subjects,resources,enabled) VALUES ($1,$2,'deny',$3,$4,$5,'[]',true)")
        .bind(deny_id).bind(format!("pip567-monitoring-deny-{host}"))
        .bind(json!([Action::Create])).bind(json!([ResourceType::Monitoring]))
        .bind(json!([format!("user:{owner}")])).execute(pool).await?;
    let mut redis = harness.state.redis.clone();
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut redis)
        .await?;
    assert_owner_sees_vm(&harness.app, &harness.cookie, host).await?;
    assert_eq!(
        post(&harness.app, Some(&token), &body).await?.0,
        StatusCode::FORBIDDEN,
        "monitoring Create revoked"
    );
    sqlx::query("UPDATE rbac_policy SET actions=$2 WHERE id=$1")
        .bind(deny_id)
        .bind(json!([Action::Update]))
        .execute(pool)
        .await?;
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut redis)
        .await?;
    assert_owner_sees_vm(&harness.app, &harness.cookie, host).await?;
    assert_eq!(
        post(&harness.app, Some(&token), &body).await?.0,
        StatusCode::FORBIDDEN,
        "monitoring Update revoked"
    );
    sqlx::query("DELETE FROM rbac_policy WHERE id=$1")
        .bind(deny_id)
        .execute(pool)
        .await?;
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut redis)
        .await?;
    assert_eq!(
        post(&harness.app, Some(&token), &body).await?.0,
        StatusCode::CREATED,
        "restored owner permissions"
    );
    let (revoked_id, revoked_token) = mint(
        &harness.state,
        run_id,
        JobTokenAudience::Sandbox,
        &["artifact:create"],
    )
    .await?;
    sqlx::query("UPDATE playbook_job_token SET status='revoked', revoked_at=now() WHERE id=$1")
        .bind(revoked_id)
        .execute(pool)
        .await?;
    assert_eq!(
        post(&harness.app, Some(&revoked_token), &body).await?.0,
        StatusCode::UNAUTHORIZED
    );
    let result = harness
        .state
        .services
        .playbooks
        .create_artifact_with_job_token(
            run_id,
            &revoked_token,
            artifact(),
            JobTokenAudience::Sandbox,
            chrono::Utc::now(),
        )
        .await;
    assert!(
        matches!(
            result,
            Err(piping_inventory_domain::errors::AppError::Auth(_))
        ),
        "transaction must reject revoked token"
    );
    let (mismatched_id, mismatched_token) = mint(
        &harness.state,
        run_id,
        JobTokenAudience::Sandbox,
        &["artifact:create"],
    )
    .await?;
    sqlx::query("UPDATE playbook_job_token SET metadata=jsonb_set(metadata, '{owner_user_id}', to_jsonb($2::text)) WHERE id=$1")
        .bind(mismatched_id).bind(Uuid::now_v7().to_string()).execute(pool).await?;
    let result = harness
        .state
        .services
        .playbooks
        .create_artifact_with_job_token(
            run_id,
            &mismatched_token,
            artifact(),
            JobTokenAudience::Sandbox,
            chrono::Utc::now(),
        )
        .await;
    assert!(
        matches!(
            result,
            Err(piping_inventory_domain::errors::AppError::Auth(_))
        ),
        "transaction must reject a mismatched owner binding"
    );
    sqlx::query("UPDATE identity_user SET status='inactive' WHERE username=$1")
        .bind(common::TEST_ADMIN_USERNAME)
        .execute(pool)
        .await?;
    assert_eq!(
        post(&harness.app, Some(&token), &body).await?.0,
        StatusCode::UNAUTHORIZED
    );
    let result = harness
        .state
        .services
        .playbooks
        .create_artifact_with_job_token(
            run_id,
            &token,
            artifact(),
            JobTokenAudience::Sandbox,
            chrono::Utc::now(),
        )
        .await;
    assert!(
        matches!(
            result,
            Err(piping_inventory_domain::errors::AppError::Auth(_))
        ),
        "transaction must reject inactive owner"
    );
    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The report artifact, its quotas and the reconciled projection are one
/// transaction: a reconciliation failure leaves no artifact behind, and the same
/// report then commits both together.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn discovery_report_artifact_and_projection_commit_together() -> Result {
    use piping_inventory_domain::inventory::application::mutation_context::{
        InternalMutationOrigin, InventoryMutationContext,
    };
    use piping_inventory_domain::inventory::infrastructure::persistence::repositories::write_transaction;

    let harness = isolated_app::harness("pip756_discovery_atomic", 16).await?;
    let app = &harness.app;
    let pool = &harness.state.db_pool;
    let (device, _) = common::seed_device(pool, "pip756").await?;
    let (site, role): (Uuid, Uuid) =
        sqlx::query_as("SELECT site_id, role_id FROM dcim_device WHERE id=$1")
            .bind(device)
            .fetch_one(pool)
            .await?;
    let host = Uuid::now_v7();
    let name = format!("pip756-{}", host.simple());
    let address = Uuid::now_v7();
    let mut tx = pool.begin().await?;
    InventoryMutationContext::internal(InternalMutationOrigin::RestoreRun(Uuid::now_v7()))?
        .scope(write_transaction::initialize(&mut tx))
        .await?;
    sqlx::query("INSERT INTO ipam_ipaddress(id,custom_field_data,address,status,dns_name,description,comments) VALUES ($1,'{}','192.0.2.20/32'::inet,'active','','','')")
        .bind(address)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO virtualization_virtualmachine (id,custom_field_data,name,status,comments,description,interface_count,virtual_disk_count,serial,start_on_boot,site_id,role_id,primary_ip4_id) VALUES ($1,'{}',$2,'active','','',0,0,'','',$3,$4,$5)")
        .bind(host)
        .bind(&name)
        .bind(site)
        .bind(role)
        .bind(address)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    // The migrated built-in global node assignment covers 9100 on every host and
    // would make this endpoint manual coverage, which creates no profile.
    let disabled_seed = sqlx::query("UPDATE monitoring_profile_assignment SET enabled=false WHERE id=$1 AND scope_type='global' AND enabled")
        .bind(Uuid::parse_str("019ee0e0-69fb-795f-9bc3-4f26240efac1")?)
        .execute(pool)
        .await?;
    assert_eq!(
        disabled_seed.rows_affected(),
        1,
        "migrated default node assignment"
    );
    let slug = piping_monitoring::infrastructure::discovery_store::discovery_profile_slug(
        "virtual_machine",
        host,
    );
    let (run_id, group, target, _) = run(&harness.state, host, &name, json!({})).await?;
    let principal = Uuid::now_v7();
    let principal_name = format!("discovery-{principal}");
    sqlx::query(
        "INSERT INTO service_principal(id, name, slug, kind) VALUES ($1, $2, $2, 'playbook')",
    )
    .bind(principal)
    .bind(&principal_name)
    .execute(pool)
    .await?;
    sqlx::query("UPDATE playbook_run_group SET requested_by_user_id=NULL, service_principal_id=$2, dispatch_id=$3, dispatch_attempt=1 WHERE id=$1")
        .bind(group)
        .bind(principal)
        .bind(Uuid::now_v7())
        .execute(pool)
        .await?;
    let write_policy = Uuid::now_v7();
    for (id, resource, actions, pattern) in [
        (
            Uuid::now_v7(),
            ResourceType::Inventory,
            vec![Action::Read],
            "inventory:*".to_string(),
        ),
        (
            Uuid::now_v7(),
            ResourceType::ConnectionTarget,
            vec![Action::Read],
            format!("connection_target:{target}"),
        ),
        (
            write_policy,
            ResourceType::Monitoring,
            vec![Action::Create, Action::Update],
            "monitoring:*".to_string(),
        ),
    ] {
        sqlx::query("INSERT INTO rbac_policy(id, name, effect, actions, resource_types, subjects, resources) VALUES ($1,$2,'allow',$3,$4,$5,$6)")
            .bind(id)
            .bind(format!("discovery-{id}"))
            .bind(json!(actions))
            .bind(json!([resource]))
            .bind(json!([format!("service_principal:{principal}")]))
            .bind(json!([pattern]))
            .execute(pool)
            .await?;
    }
    let (_, token) = mint(
        &harness.state,
        run_id,
        JobTokenAudience::Sandbox,
        &["artifact:create"],
    )
    .await?;
    let listener =
        r#"tcp LISTEN 0 4096 0.0.0.0:9100 0.0.0.0:* users:(("node_exporter",pid=1,fd=3))"#;
    let body = collection(run_id, group, target, host, &name, 1, listener);

    // The projection write fails after the artifact row was already inserted in
    // the same transaction, so the artifact must not survive the rollback.
    sqlx::query(
        "ALTER TABLE monitoring_profile ADD CONSTRAINT pip756_discovery_atomic \
         CHECK (slug NOT LIKE 'discovery-%')",
    )
    .execute(pool)
    .await?;
    let (status, response) = common::request_with_auth(
        app,
        "POST",
        REPORT,
        Some(&body.to_string()),
        None,
        Some(&token),
    )
    .await?;
    assert!(
        !status.is_success(),
        "a failed reconciliation must fail the request: {status} {}",
        String::from_utf8_lossy(&response)
    );
    let artifacts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM playbook_artifact \
         WHERE run_id=$1 AND artifact_type='exporter-discovery-report'",
    )
    .bind(run_id)
    .fetch_one(pool)
    .await?;
    assert_eq!(
        artifacts, 0,
        "a failed reconciliation must not leave a report artifact"
    );
    let profiles: i64 = sqlx::query_scalar("SELECT count(*) FROM monitoring_profile WHERE slug=$1")
        .bind(&slug)
        .fetch_one(pool)
        .await?;
    assert_eq!(profiles, 0, "a failed reconciliation must not project");
    sqlx::query("ALTER TABLE monitoring_profile DROP CONSTRAINT pip756_discovery_atomic")
        .execute(pool)
        .await?;

    let mut edit = pool.begin().await?;
    sqlx::query("UPDATE rbac_policy SET enabled=false WHERE id=$1")
        .bind(write_policy)
        .execute(&mut *edit)
        .await?;
    assert_eq!(
        post(app, Some(&token), &body).await?.0,
        StatusCode::SERVICE_UNAVAILABLE,
        "an in-flight policy change cannot overlap the report commit"
    );
    edit.rollback().await?;

    let mut site_edit = pool.begin().await?;
    sqlx::query("SELECT id FROM dcim_site WHERE id = $1 FOR UPDATE")
        .bind(site)
        .fetch_one(&mut *site_edit)
        .await?;
    assert_eq!(
        tokio::time::timeout(
            std::time::Duration::from_secs(8),
            post(app, Some(&token), &body)
        )
        .await??
        .0,
        StatusCode::SERVICE_UNAVAILABLE,
        "the report cannot wait for a Site while holding its host"
    );
    site_edit.rollback().await?;

    // The same report then stores the artifact and the projection together.
    let (status, stored) = post(app, Some(&token), &body).await?;
    assert_eq!(status, StatusCode::CREATED, "{stored}");
    assert_eq!(stored["reconcile"]["created"], 1, "{stored}");

    sqlx::query("UPDATE rbac_policy SET actions=$2 WHERE id=$1")
        .bind(write_policy)
        .bind(json!([Action::Create]))
        .execute(pool)
        .await?;
    let replay = collection(run_id, group, target, host, &name, 2, listener);
    assert_eq!(
        post(app, Some(&token), &replay).await?.0,
        StatusCode::FORBIDDEN,
        "an unrevoked sandbox token does not restore Monitoring Update"
    );
    let artifacts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM playbook_artifact \
         WHERE run_id=$1 AND artifact_type='exporter-discovery-report'",
    )
    .bind(run_id)
    .fetch_one(pool)
    .await?;
    assert_eq!(artifacts, 1, "one report artifact per committed report");
    let profiles: i64 = sqlx::query_scalar("SELECT count(*) FROM monitoring_profile WHERE slug=$1")
        .bind(&slug)
        .fetch_one(pool)
        .await?;
    assert_eq!(
        profiles, 1,
        "the committed report owns one discovery profile"
    );
    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The report reads its authorization facets under a share lock on the exact host
/// row. A scope change that commits while the report waits for that lock is
/// therefore observed instead of authorized with the pre-wait facets: the report
/// conflicts and commits neither the artifact nor the projection.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn discovery_report_refuses_a_scope_change_during_its_facet_lock() -> Result {
    use piping_inventory_domain::inventory::application::mutation_context::{
        InternalMutationOrigin, InventoryMutationContext,
    };
    use piping_inventory_domain::inventory::infrastructure::persistence::repositories::write_transaction;

    let harness = isolated_app::harness("pip756_discovery_facet_lock", 17).await?;
    let app = &harness.app;
    let pool = &harness.state.db_pool;
    let (device, _) = common::seed_device(pool, "pip756-facet-lock").await?;
    let (site, role): (Uuid, Uuid) =
        sqlx::query_as("SELECT site_id, role_id FROM dcim_device WHERE id=$1")
            .bind(device)
            .fetch_one(pool)
            .await?;
    // A second seeded site and role give the fixture a different scope to move to.
    let (moved_device, _) = common::seed_device(pool, "pip756-facet-moved").await?;
    let (moved_site, moved_role): (Uuid, Uuid) =
        sqlx::query_as("SELECT site_id, role_id FROM dcim_device WHERE id=$1")
            .bind(moved_device)
            .fetch_one(pool)
            .await?;
    assert_ne!((site, role), (moved_site, moved_role));

    let host = Uuid::now_v7();
    let name = format!("pip756-facet-{}", host.simple());
    let address = Uuid::now_v7();
    let mut seed = pool.begin().await?;
    InventoryMutationContext::internal(InternalMutationOrigin::RestoreRun(Uuid::now_v7()))?
        .scope(write_transaction::initialize(&mut seed))
        .await?;
    sqlx::query("INSERT INTO ipam_ipaddress(id,custom_field_data,address,status,dns_name,description,comments) VALUES ($1,'{}','192.0.2.31/32'::inet,'active','','','')")
        .bind(address)
        .execute(&mut *seed)
        .await?;
    sqlx::query("INSERT INTO virtualization_virtualmachine (id,custom_field_data,name,status,comments,description,interface_count,virtual_disk_count,serial,start_on_boot,site_id,role_id,primary_ip4_id) VALUES ($1,'{}',$2,'active','','',0,0,'','',$3,$4,$5)")
        .bind(host)
        .bind(&name)
        .bind(site)
        .bind(role)
        .bind(address)
        .execute(&mut *seed)
        .await?;
    seed.commit().await?;

    let (run_id, group, target, token) = run(&harness.state, host, &name, json!({})).await?;
    let listener =
        r#"tcp LISTEN 0 4096 0.0.0.0:9100 0.0.0.0:* users:(("node_exporter",pid=1,fd=3))"#;
    let body = collection(run_id, group, target, host, &name, 1, listener);

    // Hold the exact host row and move it to another site and role, uncommitted.
    let mut edit = pool.begin().await?;
    InventoryMutationContext::internal(InternalMutationOrigin::RestoreRun(Uuid::now_v7()))?
        .scope(write_transaction::initialize(&mut edit))
        .await?;
    sqlx::query("UPDATE virtualization_virtualmachine SET site_id=$2, role_id=$3 WHERE id=$1")
        .bind(host)
        .bind(moved_site)
        .bind(moved_role)
        .execute(&mut *edit)
        .await?;
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *edit)
        .await?;
    let mut pending = {
        let app = app.clone();
        let token = token.clone();
        let payload = body.to_string();
        tokio::spawn(async move {
            common::request_with_auth(&app, "POST", REPORT, Some(&payload), None, Some(&token))
                .await
        })
    };
    tokio::select! {
        answered = &mut pending => {
            return Err(format!(
                "the report answered before waiting for the facet lock: {answered:?}"
            )
            .into());
        }
        waited = tokio::time::timeout(std::time::Duration::from_secs(8), async {
            let mut tick = tokio::time::interval(std::time::Duration::from_millis(20));
            loop {
                tick.tick().await;
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks l \
                     WHERE l.locktype = 'transactionid' AND NOT l.granted \
                       AND $1 = ANY(pg_blocking_pids(l.pid)))",
                )
                .bind(holder_pid)
                .fetch_one(pool)
                .await?;
                if waiting {
                    return Ok::<(), sqlx::Error>(());
                }
            }
        }) => waited??,
    }
    edit.commit().await?;

    let (status, response) =
        tokio::time::timeout(std::time::Duration::from_secs(8), pending).await???;
    let denial: Value = serde_json::from_slice(&response)?;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a scope changed under the facet lock must conflict: {denial}"
    );
    assert_eq!(denial["code"], json!("CONFLICT"));
    let artifacts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM playbook_artifact \
         WHERE run_id=$1 AND artifact_type='exporter-discovery-report'",
    )
    .bind(run_id)
    .fetch_one(pool)
    .await?;
    assert_eq!(
        artifacts, 0,
        "a conflicted report must not commit an artifact"
    );
    let slug = piping_monitoring::infrastructure::discovery_store::discovery_profile_slug(
        "virtual_machine",
        host,
    );
    let profiles: i64 = sqlx::query_scalar("SELECT count(*) FROM monitoring_profile WHERE slug=$1")
        .bind(&slug)
        .fetch_one(pool)
        .await?;
    assert_eq!(
        profiles, 0,
        "a conflicted report must not project its scope"
    );
    isolated_app::shutdown(harness).await?;
    Ok(())
}
