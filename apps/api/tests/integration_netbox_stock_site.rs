//! A stock NetBox create, a Piping Site edit, and a NetBox read-back over TCP.
//! The same fixture also pulls one synthetic Manufacturer forward, one
//! DeviceType linked to it and one scoped Tag, and proves the pulls never write
//! to NetBox.
//! Run through `make netbox-test NETBOX_TEST_PROFILE=netbox-stock-site`.

#[path = "common/netbox_stock_fixture.rs"]
mod netbox_stock_fixture;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write as _};
use std::net::SocketAddrV4;
use std::time::Duration;

use chrono::{DateTime, FixedOffset};
use reqwest::header::{AUTHORIZATION, COOKIE, ETAG, HeaderMap, HeaderName, IF_MATCH, SET_COOKIE};
use reqwest::{Client, Method, Response};
use serde_json::{Value, json};
use uuid::Uuid;

use netbox_stock_fixture::{CALLBACK_BASE, Fixture, NETBOX_INTERNAL, Targets};

type TestResult<T = ()> = Result<T, String>;

const OBSERVE_TIMEOUT: Duration = Duration::from_secs(90);
const OBSERVE_INTERVAL: Duration = Duration::from_millis(500);

const SOURCE_ENTITY: &str = "dcim.sites";
const TARGET_ENTITY: &str = "piping.inventory.site";
const BOTH_WAYS: [&str; 6] = [
    "name",
    "slug",
    "status",
    "description",
    "comments",
    "facility",
];
const FORWARD_ONLY: [&str; 10] = [
    "owner",
    "group",
    "tenant",
    "region",
    "latitude",
    "longitude",
    "time_zone",
    "tags",
    "shipping_address",
    "physical_address",
];

fn fields() -> impl Iterator<Item = &'static str> {
    BOTH_WAYS.into_iter().chain(FORWARD_ONLY)
}

fn require(condition: bool, message: &str) -> TestResult {
    if condition {
        Ok(())
    } else {
        Err(message.into())
    }
}

#[tokio::test]
async fn requires_external_runtime_stock_netbox_site_round_trip() -> TestResult {
    let fixture = Fixture::prepare().await?;
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|_| "cannot register fixture shutdown signal")?;
    writeln!(
        io::stderr(),
        "NetBox stock Site fixture project: {}",
        fixture.project
    )
    .map_err(|_| "cannot identify the fixture project in stderr")?;
    let outcome = tokio::select! {
        outcome = async {
            let targets = fixture.start().await?;
            round_trip(&fixture, &targets).await
        } => outcome,
        _ = tokio::signal::ctrl_c() => Err("NetBox stock Site test interrupted".into()),
        _ = terminate.recv() => Err("NetBox stock Site test terminated".into()),
    };
    let cleanup = fixture.cleanup().await;
    match (outcome, cleanup) {
        (Err(test), Err(cleanup)) => Err(format!("{test}; cleanup failed: {cleanup}")),
        (test, cleanup) => test.and(cleanup),
    }
}

struct Endpoint {
    client: Client,
    address: SocketAddrV4,
    headers: HeaderMap,
}

impl Endpoint {
    fn new(client: Client, address: SocketAddrV4) -> Self {
        Self {
            client,
            address,
            headers: HeaderMap::new(),
        }
    }

    fn credential(&mut self, name: HeaderName, value: &str) -> TestResult {
        let mut header = value
            .parse::<reqwest::header::HeaderValue>()
            .map_err(|_| "invalid fixture HTTP credential")?;
        header.set_sensitive(true);
        self.headers.insert(name, header);
        Ok(())
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        expected: u16,
        body: Option<&Value>,
    ) -> TestResult<Response> {
        self.send_with_timeout(method, path, expected, body, Duration::from_secs(60))
            .await
    }

    /// Send one conditional write with an exact validator, mirroring the typed
    /// NetBox client: `If-Match` carries the server's own tag byte for byte,
    /// including the weak prefix and the quotes.
    async fn send_conditional(
        &self,
        method: Method,
        path: &str,
        validator: &str,
        expected: u16,
        body: &Value,
    ) -> TestResult {
        let response = self
            .client
            .request(method.clone(), format!("http://{}{path}", self.address))
            .headers(self.headers.clone())
            .header(IF_MATCH, validator)
            .timeout(Duration::from_secs(60))
            .json(body)
            .send()
            .await
            .map_err(|_| format!("{method} {path}: conditional request failed"))?;
        require(
            response.status().as_u16() == expected,
            &format!(
                "{method} {path}: conditional expected {expected}, got {}",
                response.status()
            ),
        )
    }

    async fn send_with_timeout(
        &self,
        method: Method,
        path: &str,
        expected: u16,
        body: Option<&Value>,
        timeout: Duration,
    ) -> TestResult<Response> {
        let mut request = self
            .client
            .request(method.clone(), format!("http://{}{path}", self.address))
            .headers(self.headers.clone())
            .timeout(timeout);
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request
            .send()
            .await
            .map_err(|_| format!("{method} {path}: request failed"))?;
        require(
            response.status().as_u16() == expected,
            &format!(
                "{method} {path}: expected {expected}, got {}",
                response.status()
            ),
        )?;
        Ok(response)
    }

    async fn get(&self, path: &str) -> TestResult<Value> {
        json_body(self.send(Method::GET, path, 200, None).await?).await
    }

    async fn post(&self, path: &str, status: u16, body: Option<&Value>) -> TestResult<Value> {
        json_body(self.send(Method::POST, path, status, body).await?).await
    }
}

async fn json_body(response: Response) -> TestResult<Value> {
    response
        .json()
        .await
        .map_err(|_| "invalid fixture HTTP JSON".into())
}

fn one_header(response: &Response, name: HeaderName) -> TestResult<String> {
    let headers = response.headers().get_all(name.clone());
    let mut headers = headers.iter();
    let first = headers.next().and_then(|header| header.to_str().ok());
    require(
        headers.next().is_none(),
        &format!("ambiguous {name} header"),
    )?;
    first
        .map(str::to_owned)
        .ok_or_else(|| format!("missing or invalid {name} header"))
}

fn id(value: &Value) -> TestResult<Uuid> {
    value
        .as_str()
        .and_then(|text| Uuid::parse_str(text).ok())
        .filter(|value| !value.is_nil())
        .ok_or_else(|| "missing or invalid resource UUID".into())
}

fn numeric_id(value: &Value) -> TestResult<u64> {
    value
        .as_u64()
        .filter(|value| *value > 0)
        .ok_or_else(|| "missing or invalid numeric resource ID".into())
}

/// NetBox spells a relation either as its integer id or as a brief object.
fn remote_relation(value: &Value) -> Option<u64> {
    match value {
        Value::Object(map) => map.get("id").and_then(Value::as_u64),
        other => other.as_u64(),
    }
}

fn mapping_ref(mapping: &Value) -> TestResult<String> {
    let logical = id(&mapping["logical_id"])?;
    let version = numeric_id(&mapping["version"])?;
    let reference = format!("{logical}:{version}");
    require(
        mapping["id"] == reference && mapping["version_id"].as_u64() == Some(version),
        "mapping did not return an immutable version",
    )?;
    Ok(reference)
}

async fn map_site(product: &Endpoint, marker: &str, provider: Uuid) -> TestResult<String> {
    let mappings: Vec<_> = fields()
        .map(|name| {
            let identity = json!({"op": "identity", "args": [{"field": name}]});
            let reverse = BOTH_WAYS.contains(&name).then(|| identity.clone());
            json!({
                "source_field": name, "target_field": name,
                "forward_transform": identity, "reverse_transform": reverse
            })
        })
        .collect();
    let path = "/api/v1/sync/mapping-configurations";
    let created = product
        .post(
            path,
            201,
            Some(&json!({
                "name": marker, "provider_id": provider, "direction": "bidirectional",
                "conflict_mode": "source_wins", "target": {"kind": "local_inventory"},
                "entity_mappings": [{
                    "source_entity": SOURCE_ENTITY, "target_entity": TARGET_ENTITY,
                    "enabled": true, "field_mappings": mappings
                }]
            })),
        )
        .await?;
    let reference = mapping_ref(&created)?;
    let persisted = product.get(&format!("{path}/{reference}")).await?;
    require(
        mapping_ref(&persisted)? == reference
            && id(&persisted["provider_id"])? == provider
            && persisted["status"] == "active"
            && persisted["direction"] == "bidirectional",
        "wrong active mapping version for the fixture provider",
    )?;
    let Some([entity]) = persisted["entity_mappings"].as_array().map(Vec::as_slice) else {
        return Err("expected one saved Site mapping".into());
    };
    let saved = entity["field_mappings"]
        .as_array()
        .ok_or("missing saved Site fields")?;
    require(
        entity["enabled"] == true
            && entity["source_entity"] == SOURCE_ENTITY
            && entity["target_entity"] == TARGET_ENTITY
            && saved.len() == fields().count(),
        "wrong saved Site entity or field count",
    )?;
    for name in fields() {
        let identity = json!({"operator": "identity", "args": {"field": name}});
        let field = saved
            .iter()
            .find(|field| field["target_field"] == name)
            .ok_or_else(|| format!("missing saved Site field: {name}"))?;
        let reverse = if BOTH_WAYS.contains(&name) {
            &identity
        } else {
            &Value::Null
        };
        require(
            field["enabled"] == true
                && field["source_field"] == name
                && field["forward_transform"] == identity
                && field.get("reverse_transform") == Some(reverse),
            &format!("wrong saved Site transform: {name}"),
        )?;
    }
    Ok(reference)
}

struct NetboxSite {
    value: Value,
    etag: String,
    modified: DateTime<FixedOffset>,
}

async fn read_site(netbox: &Endpoint, site: u64, name: &str, slug: &str) -> TestResult<NetboxSite> {
    let response = netbox
        .send(Method::GET, &format!("/api/dcim/sites/{site}/"), 200, None)
        .await?;
    let etag = one_header(&response, ETAG)?;
    let validator = etag.strip_prefix("W/").unwrap_or(&etag);
    require(
        validator.len() > 2 && validator.starts_with('"') && validator.ends_with('"'),
        "NetBox Site did not return an ETag",
    )?;
    let value = json_body(response).await?;
    let modified = value["last_updated"]
        .as_str()
        .and_then(|time| DateTime::parse_from_rfc3339(time).ok())
        .ok_or("missing NetBox Site last_updated")?;
    require(
        value["id"].as_u64() == Some(site)
            && value["name"] == name
            && value["slug"] == slug
            && fields().all(|field| value.get(field).is_some()),
        "unexpected NetBox Site identity or missing mapped fields",
    )?;
    Ok(NetboxSite {
        value,
        etag,
        modified,
    })
}

async fn terminal_event(
    targets: &Targets<'_>,
    query: &str,
    terminal: impl Fn(&Value) -> bool,
    step: &str,
) -> TestResult<Value> {
    tokio::time::timeout(OBSERVE_TIMEOUT, async {
        loop {
            let rows = targets.read_json(query).await?;
            let rows = rows.as_array().ok_or("invalid event observations")?;
            require(
                rows.len() <= 1,
                &format!("{step}: more than one matching event"),
            )?;
            if let Some(row) = rows.first().filter(|row| terminal(row)) {
                return Ok(row.clone());
            }
            tokio::time::sleep(OBSERVE_INTERVAL).await;
        }
    })
    .await
    .map_err(|_| format!("{step}: timed out"))?
}

async fn check_inbound(
    targets: &Targets<'_>,
    provider: Uuid,
    principal: Uuid,
    site: u64,
    request: Uuid,
) -> TestResult {
    let inbound = terminal_event(targets, &format!(
        "SELECT coalesce(jsonb_agg(jsonb_build_object(
            'status', e.status, 'request_id', e.request_id, 'source_actor', EXISTS (
                SELECT 1 FROM audit_event a WHERE a.target_id=e.source_id
                  AND a.event_type='sync.webhook.inbound.applied'
                  AND a.actor_kind='service_principal' AND a.actor_service_principal_id='{principal}'
                  AND a.metadata #>> '{{audit_context,correlation,causation_id}}'=e.id::text
            )
         )), '[]'::jsonb) FROM sync_webhook_event e
         WHERE e.source_id='{provider}' AND e.event_type='created' AND e.model='dcim.site'
           AND e.dedup_key LIKE '%:created:dcim.site:{site}'"
    ), |row| row["status"] == "failed" || (row["status"] == "applied" && row["source_actor"] == true),
    "stock create callback and its source audit").await?;
    require(
        inbound["status"] == "applied"
            && inbound["source_actor"] == true
            && id(&inbound["request_id"])? == request,
        "stock create was not applied by the correlated source principal",
    )
}

async fn baseline(
    targets: &Targets<'_>,
    domain: Uuid,
    site: u64,
    name: &str,
) -> TestResult<(Uuid, u64)> {
    let row = targets.read_json(&format!(
        "SELECT jsonb_build_object(
          'local_id', b.local_id, 'generation', s.local_generation, 'ack', s.acknowledged_generation,
          'fields', (SELECT jsonb_object_agg(f.source_field, jsonb_build_array(f.local_value, f.remote_value))
            FROM sync_live_field f WHERE f.domain_id=b.domain_id AND f.source_entity=b.source_entity
              AND f.local_id=b.local_id AND f.local_present AND f.remote_present),
          'unresolved', (SELECT count(*) FROM sync_live_conflict c
            WHERE c.domain_id=b.domain_id AND c.source_entity=b.source_entity AND c.local_id=b.local_id
              AND c.resolved_at IS NULL))
         FROM sync_inventory_binding b JOIN sync_live_state s
              USING (domain_id, source_entity, target_entity, external_id, local_id)
         WHERE b.domain_id='{domain}' AND b.source_entity='{SOURCE_ENTITY}'
           AND b.target_entity='{TARGET_ENTITY}' AND b.external_id='{site}' AND s.lifecycle='active'"
    )).await?;
    let generation = row["generation"]
        .as_u64()
        .ok_or("missing active Site binding/generation")?;
    let bound = row["fields"]
        .as_object()
        .ok_or("missing Site field baseline")?;
    require(
        row["ack"].as_u64() == Some(generation)
            && row["unresolved"] == 0
            && bound.len() == fields().count()
            && fields().all(|field| bound.contains_key(field))
            && bound.get("name") == Some(&json!([name, name])),
        "unexpected acknowledged Site baseline",
    )?;
    Ok((id(&row["local_id"])?, generation))
}

fn outbound_query(provider: Uuid, local: Uuid) -> String {
    format!(
        "SELECT coalesce(jsonb_agg(jsonb_build_object(
            'id', id, 'status', status, 'claim', claim_generation, 'mapping', payload->>'mapping_version'
         )), '[]'::jsonb) FROM sync_outbound_event
         WHERE source_id='{provider}' AND resource_type='{SOURCE_ENTITY}' AND operation='update'
           AND payload->>'local_id'='{local}'"
    )
}

fn outbound_update(row: &Value, mapping: &str) -> TestResult<Uuid> {
    require(
        row["status"] == "succeeded" && row["claim"] == 1 && row["mapping"] == mapping,
        "worker did not complete one update pinned to the saved Site mapping",
    )?;
    id(&row["id"])
}

async fn check_outbound(
    targets: &Targets<'_>,
    provider: Uuid,
    local: Uuid,
    mapping: &str,
) -> TestResult<Uuid> {
    let row = terminal_event(
        targets,
        &outbound_query(provider, local),
        |row| row["status"] == "succeeded" || row["status"] == "dead_letter",
        "outbound worker",
    )
    .await?;
    outbound_update(&row, mapping)
}

async fn settled_outbound(
    targets: &Targets<'_>,
    provider: Uuid,
    local: Uuid,
    mapping: &str,
    expected: Uuid,
) -> TestResult {
    // One re-read of the same observation; the identity of the completed
    // outbound record must not change across the settling tick.
    let rows = targets.read_json(&outbound_query(provider, local)).await?;
    let Some([row]) = rows.as_array().map(Vec::as_slice) else {
        return Err("expected exactly one settled outbound update for the Site".into());
    };
    require(
        outbound_update(row, mapping)? == expected,
        "settled outbound update is not the record the worker completed",
    )
}

struct Metrics {
    accepted: u64,
    gets: u64,
    patches: u64,
    successful_patches: u64,
    posts: u64,
    deletes: u64,
    outbox_ticks: u64,
}

fn counter(text: &str, metric: &str, labels: &[&str]) -> TestResult<u64> {
    text.lines()
        .filter_map(|line| {
            line.strip_prefix(metric)?
                .strip_prefix('{')?
                .split_once("} ")
        })
        .filter(|(tags, _)| {
            labels
                .iter()
                .all(|expected| tags.split(',').any(|tag| tag == *expected))
        })
        .try_fold(0, |total, (_, count)| {
            count
                .trim()
                .parse::<u64>()
                .map(|count| total + count)
                .map_err(|_| "invalid fixture metric counter".into())
        })
}

async fn metrics(endpoint: &Endpoint) -> TestResult<Metrics> {
    let text = endpoint
        .send(Method::GET, "/metrics", 200, None)
        .await?
        .text()
        .await
        .map_err(|_| "invalid fixture metrics response")?;
    let calls = "piping_external_calls_total";
    Ok(Metrics {
        accepted: counter(
            &text,
            "piping_http_requests_total",
            &[
                r#"method="POST""#,
                r#"route="/api/v1/webhooks/netbox/:uuid""#,
                r#"status="202""#,
            ],
        )?,
        gets: counter(
            &text,
            calls,
            &[
                r#"target="netbox""#,
                r#"operation="get""#,
                r#"outcome="success""#,
            ],
        )?,
        patches: counter(
            &text,
            calls,
            &[r#"target="netbox""#, r#"operation="patch""#],
        )?,
        successful_patches: counter(
            &text,
            calls,
            &[
                r#"target="netbox""#,
                r#"operation="patch""#,
                r#"outcome="success""#,
            ],
        )?,
        posts: counter(&text, calls, &[r#"target="netbox""#, r#"operation="post""#])?,
        deletes: counter(
            &text,
            calls,
            &[r#"target="netbox""#, r#"operation="delete""#],
        )?,
        outbox_ticks: counter(
            &text,
            "piping_worker_ticks_total",
            &[r#"worker="outbox""#, r#"outcome="ok""#],
        )?,
    })
}

/// Wait for a completed outbox tick that started after the acknowledged
/// generation, not for the tick that produced it.
async fn wait_for_outbox_tick(endpoint: &Endpoint, target: u64) -> TestResult<Metrics> {
    tokio::time::timeout(OBSERVE_TIMEOUT, async {
        loop {
            let observed = metrics(endpoint).await?;
            if observed.outbox_ticks >= target {
                return Ok(observed);
            }
            tokio::time::sleep(OBSERVE_INTERVAL).await;
        }
    })
    .await
    .map_err(|_| "subsequent outbox tick did not settle".to_string())?
}

async fn round_trip(fixture: &Fixture, targets: &Targets<'_>) -> TestResult {
    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|_| "cannot create fixture HTTP client")?;
    let mut netbox = Endpoint::new(client.clone(), targets.netbox);
    netbox.credential(AUTHORIZATION, &format!("Token {}", fixture.netbox_token))?;
    require(
        netbox.get("/api/status/").await?["netbox-version"] == "4.7.1",
        "wrong stock NetBox version",
    )?;

    let mut product = Endpoint::new(client.clone(), targets.backend);
    let login = product
        .send(
            Method::POST,
            "/api/v1/auth/login",
            200,
            Some(&json!({"identifier": "admin", "password": fixture.admin_password()})),
        )
        .await?;
    let cookies: Vec<_> = login
        .headers()
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|value| {
            value
                .to_str()
                .ok()?
                .split_once(';')
                .map(|(cookie, _)| cookie)
        })
        .collect();
    require(!cookies.is_empty(), "local login did not issue a cookie")?;
    product.credential(COOKIE, &cookies.join("; "))?;
    let mut scrape = Endpoint::new(client, targets.backend);
    scrape.credential(
        AUTHORIZATION,
        &format!("Bearer {}", fixture.metrics_token()),
    )?;

    let marker = format!("site-{}", Uuid::new_v4().simple());
    let created = product
        .post(
            "/api/v1/providers",
            201,
            Some(&json!({
                "name": marker, "provider_type": "netbox", "is_enabled": true, "bootstrap": false,
                "config": {
                    "base_url": NETBOX_INTERNAL, "api_token": fixture.netbox_token,
                    "page_size": 100, "sync_mode": "bidirectional", "webhook_events": ["created"],
                    "webhook_secret": fixture.webhook_secret
                }
            })),
        )
        .await?;
    require(
        created["is_enabled"] == true && created["config"]["base_url"] == NETBOX_INTERNAL,
        "wrong fixture provider transport",
    )?;
    let provider = id(&created["id"])?;
    let source = format!("/api/v1/providers/{provider}");
    let principal = product.get(&format!("{source}/service-principal")).await?;
    require(
        principal["status"] == "active",
        "source principal is not active",
    )?;
    let domain = id(&principal["domain_id"])?;
    let actor = id(&principal["service_principal_id"])?;
    let mapping = map_site(&product, &marker, provider).await?;
    let boot = product
        .post(&format!("{source}/bootstrap"), 200, None)
        .await?;
    require(
        id(&boot["source_id"])? == provider && boot["status"] == "ready",
        "source bootstrap not ready",
    )?;
    let hook = boot["external_webhook_id"]
        .as_str()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|id| *id > 0)
        .ok_or("invalid NetBox webhook ID")?;
    let webhook = netbox.get(&format!("/api/extras/webhooks/{hook}/")).await?;
    require(
        webhook["payload_url"] == format!("{CALLBACK_BASE}/api/v1/webhooks/netbox/{provider}"),
        "stock webhook callback is not on the fixture network",
    )?;
    stock_pull_round_trip(&fixture, targets, &netbox, &product, &scrape).await?;
    let initial = metrics(&scrape).await?;

    let mut values = json!({
        "name": marker, "slug": marker, "status": "active",
        "description": marker, "comments": marker, "facility": marker,
    });
    let creation = netbox
        .send(Method::POST, "/api/dcim/sites/", 201, Some(&values))
        .await?;
    let request = Uuid::parse_str(&one_header(
        &creation,
        HeaderName::from_static("x-request-id"),
    )?)
    .map_err(|_| "invalid stock NetBox create request ID")?;
    let created = json_body(creation).await?;
    let site = numeric_id(&created["id"])?;
    require(
        created["slug"] == marker,
        "NetBox did not return the created Site",
    )?;
    let before = read_site(&netbox, site, &marker, &marker).await?;
    check_inbound(targets, provider, actor, site, request).await?;
    let (local, generation) = baseline(targets, domain, site, &marker).await?;
    let site_path = format!("/api/v1/inventory/sites/{local}");
    require(
        product.get(&site_path).await?["name"] == marker,
        "missing inbound local Site",
    )?;
    let inbound = metrics(&scrape).await?;
    require(
        inbound.accepted == initial.accepted + 1
            && inbound.gets > initial.gets
            && inbound.patches == initial.patches,
        "missing stock callback HTTP 202 or NetBox re-read before the local edit",
    )?;

    let updated = format!("{marker}-updated");
    values["name"] = json!(updated);
    let reply = json_body(
        product
            .send(Method::PUT, &site_path, 200, Some(&values))
            .await?,
    )
    .await?;
    require(
        reply["name"] == updated,
        "Piping did not return the local Site edit",
    )?;
    let outbound = check_outbound(targets, provider, local, &mapping).await?;
    let after = read_site(&netbox, site, &updated, &marker).await?;
    require(
        after.etag != before.etag && after.modified > before.modified,
        "NetBox Site version did not advance",
    )?;
    for field in fields().filter(|field| *field != "name") {
        require(
            before.value[field] == after.value[field],
            &format!("NetBox Site changed another field: {field}"),
        )?;
    }
    // The stock Site now carries a new real ETag. A conditional PATCH that still
    // presents the previous validator is refused by the source: no write and no
    // change record follows.
    let site_changes = object_changes(&netbox, "dcim.site", site).await?;
    netbox
        .send_conditional(
            Method::PATCH,
            &format!("/api/dcim/sites/{site}/"),
            &before.etag,
            412,
            &json!({"description": format!("{marker}-stale")}),
        )
        .await?;
    let unchanged = read_site(&netbox, site, &updated, &marker).await?;
    require(
        unchanged.etag == after.etag && unchanged.modified == after.modified,
        "a stale conditional PATCH moved the stock Site version",
    )?;
    for field in fields() {
        require(
            unchanged.value[field] == after.value[field],
            &format!("a stale conditional PATCH changed the stock Site: {field}"),
        )?;
    }
    require(
        object_changes(&netbox, "dcim.site", site).await? == site_changes,
        "a stale conditional PATCH wrote a stock Site ObjectChange",
    )?;
    let (bound, next) = baseline(targets, domain, site, &updated).await?;
    require(
        bound == local && next > generation,
        "acknowledged generation did not advance for the Site binding",
    )?;
    let dispatched = metrics(&scrape).await?;
    require(
        dispatched.patches == inbound.patches + 1
            && dispatched.successful_patches == inbound.successful_patches + 1,
        "expected exactly one successful NetBox PATCH by the worker",
    )?;
    // The accepted PATCH and its acknowledgement are visible before the tick
    // that performed them is counted, so this observed counter may or may not
    // include that tick. Two later completions prove one tick started after the
    // acknowledgement either way; the containing tick alone is not enough.
    let target = dispatched
        .outbox_ticks
        .checked_add(2)
        .ok_or("outbox tick counter overflow")?;
    let settled = wait_for_outbox_tick(&scrape, target).await?;
    require(
        settled.patches == dispatched.patches
            && settled.successful_patches == dispatched.successful_patches
            && settled.outbox_ticks >= target,
        "a subsequent outbox tick repeated or moved the NetBox PATCH",
    )?;
    let (confirmed, acknowledged) = baseline(targets, domain, site, &updated).await?;
    require(
        confirmed == local && acknowledged == next,
        "Site identity or acknowledged generation changed across the settling tick",
    )?;
    settled_outbound(targets, provider, local, &mapping, outbound).await
}

// ---------------------------------------------------------------------------
// Manufacturer and DeviceType pull-forward over the same stock source
// ---------------------------------------------------------------------------

const MANUFACTURER_SOURCE: &str = "dcim.manufacturers";
const MANUFACTURER_TARGET: &str = "piping.inventory.manufacturer";
const DEVICE_TYPE_SOURCE: &str = "dcim.device-types";
const DEVICE_TYPE_TARGET: &str = "piping.inventory.devicetype";
const DEVICE_TYPE_CONTENT_TYPE: &str = "dcim.devicetype";
const TAG_SOURCE: &str = "extras.tags";
const TAG_TARGET: &str = "piping.inventory.tag";
const PULL_TIMEOUT: Duration = Duration::from_secs(300);

/// Map every local inventory resource from the live stock source catalogue.
///
/// The standard pull refuses a partial manifest, so the mapping covers every
/// resource the local target declares. Only fields the source capability
/// actually grants are mapped, each with the identity transform and no reverse
/// expression.
async fn map_pull_catalogue(
    product: &Endpoint,
    provider: Uuid,
    marker: &str,
) -> TestResult<String> {
    let catalogue = product
        .get(&format!(
            "/api/v1/providers/{provider}/source-catalogue?direction=pull"
        ))
        .await?;
    let capabilities = catalogue["capabilities"]
        .as_array()
        .ok_or("the stock source catalogue has no capabilities")?;
    let mut allowed: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for capability in capabilities {
        let entity = capability["entity"]
            .as_str()
            .ok_or("a source capability has no entity")?;
        let fields = capability["fields"]
            .as_array()
            .ok_or_else(|| format!("source capability {entity} has no fields"))?;
        let entry = allowed.entry(entity.to_string()).or_default();
        for field in fields {
            let name = field
                .as_str()
                .ok_or_else(|| format!("source capability {entity} has a non-string field"))?;
            entry.insert(name.to_string());
        }
    }
    let targets = product
        .get("/api/v1/sync/targets/local-inventory/resources")
        .await?;
    let resources = targets["resources"]
        .as_array()
        .ok_or("the local inventory catalogue has no resources")?;
    let mut entity_mappings = Vec::with_capacity(resources.len());
    for resource in resources {
        let source_entity = resource["source_entity"]
            .as_str()
            .ok_or("a local resource has no source entity")?;
        let target_entity = resource["target_entity"]
            .as_str()
            .ok_or("a local resource has no target entity")?;
        let source_fields = allowed
            .get(source_entity)
            .ok_or_else(|| format!("the stock source catalogue does not expose {source_entity}"))?;
        let fields = resource["fields"]
            .as_array()
            .ok_or_else(|| format!("local resource {source_entity} has no fields"))?;
        let mut field_mappings = Vec::new();
        for field in fields {
            let name = field["name"].as_str().ok_or_else(|| {
                format!("local resource {source_entity} has a field without a name")
            })?;
            if !source_fields.contains(name) {
                continue;
            }
            field_mappings.push(json!({
                "source_field": name,
                "target_field": name,
                "forward_transform": {"op": "identity", "args": [{"field": name}]},
                "reverse_transform": null,
            }));
        }
        entity_mappings.push(json!({
            "source_entity": source_entity,
            "target_entity": target_entity,
            "enabled": true,
            "field_mappings": field_mappings,
        }));
    }
    let created = product
        .post(
            "/api/v1/sync/mapping-configurations",
            201,
            Some(&json!({
                "name": marker,
                "provider_id": provider,
                "direction": "pull",
                "conflict_mode": "source_wins",
                "target": {"kind": "local_inventory"},
                "entity_mappings": entity_mappings,
            })),
        )
        .await?;
    let reference = mapping_ref(&created)?;
    let persisted = product
        .get(&format!("/api/v1/sync/mapping-configurations/{reference}"))
        .await?;
    let saved = persisted["entity_mappings"]
        .as_array()
        .ok_or("the saved pull mapping has no entities")?;
    require(
        persisted["direction"] == "pull"
            && saved.len() == resources.len()
            && saved.iter().all(|entity| {
                entity["field_mappings"].as_array().is_some_and(|fields| {
                    fields
                        .iter()
                        .all(|field| field["reverse_transform"].is_null())
                })
            }),
        "the saved pull mapping is not forward-only over the whole catalogue",
    )?;
    Ok(reference)
}

async fn pull_catalogue(
    product: &Endpoint,
    provider: Uuid,
    mapping: &str,
    before: &Metrics,
    scrape: &Endpoint,
) -> TestResult {
    let job = product
        .send_with_timeout(
            Method::POST,
            "/api/v1/sync/jobs",
            200,
            Some(&json!({
                "provider_id": provider,
                "mapping_version": mapping,
            })),
            PULL_TIMEOUT,
        )
        .await?;
    let job = json_body(job).await?;
    require(
        job["status"] == "completed"
            && job["provider_id"] == provider.to_string()
            && job["mapping_version"] == mapping,
        "the standard Piping pull did not complete on the requested mapping",
    )?;
    let after = metrics(scrape).await?;
    require(
        after.gets > before.gets,
        "the standard pull did not read the stock source",
    )?;
    require(
        after.patches == before.patches
            && after.successful_patches == before.successful_patches
            && after.posts == before.posts
            && after.deletes == before.deletes,
        "the pull issued an outbound NetBox write",
    )
}

/// One provider binding per (domain, source entity, target entity, remote id).
async fn unique_binding(
    targets: &Targets<'_>,
    domain: Uuid,
    source: &str,
    target: &str,
    remote: u64,
) -> TestResult<Value> {
    let row = targets
        .read_json(&format!(
            "SELECT jsonb_build_object('local_id', b.local_id, 'rows', count(*) OVER ())
             FROM sync_inventory_binding b
             WHERE b.domain_id='{domain}' AND b.source_entity='{source}'
               AND b.target_entity='{target}' AND b.external_id='{remote}'"
        ))
        .await?;
    require(
        row["rows"] == 1 && id(&row["local_id"]).is_ok(),
        &format!("expected exactly one {source} binding"),
    )?;
    Ok(row)
}

async fn source_outbound(targets: &Targets<'_>, provider: Uuid, entity: &str) -> TestResult<Value> {
    targets
        .read_json(&format!(
            "SELECT coalesce(jsonb_agg(jsonb_build_object(
                'id', id, 'status', status, 'operation', operation
             )), '[]'::jsonb) FROM sync_outbound_event
             WHERE source_id='{provider}' AND resource_type='{entity}'"
        ))
        .await
}

fn object_change_action(change: &Value) -> Option<&str> {
    change["action"]
        .as_str()
        .or_else(|| change["action"]["value"].as_str())
}

async fn object_changes(
    netbox: &Endpoint,
    changed_type: &str,
    remote: u64,
) -> TestResult<Vec<Value>> {
    let page = netbox
        .get(&format!(
            "/api/core/object-changes/?changed_object_type={changed_type}\
             &changed_object_id={remote}&limit=100"
        ))
        .await?;
    let count = page["count"]
        .as_u64()
        .ok_or("the stock object change page has no count")?;
    let results = page["results"]
        .as_array()
        .ok_or("the stock object change page has no results")?;
    require(
        count == results.len() as u64 && count <= 100,
        "the stock object change page is incomplete",
    )?;
    require(
        results.iter().all(|change| {
            change["changed_object_type"] == changed_type
                && change["changed_object_id"] == json!(remote)
        }),
        "a stock object change belongs to another object",
    )?;
    Ok(results.clone())
}

/// The native DeviceType row behind the binding: its relation and the scalar
/// the fixture scalar PATCH rewrites.
async fn device_type_row(targets: &Targets<'_>, local: Uuid) -> TestResult<Value> {
    targets
        .read_json(&format!(
            "SELECT jsonb_build_object(
                'manufacturer_id', manufacturer_id, 'description', description
             ) FROM dcim_devicetype WHERE id='{local}'"
        ))
        .await
}

/// One bound Tag with its native content-type scope, read through the typed
/// registry join rather than a stored token list.
async fn tag_row(targets: &Targets<'_>, local: Uuid) -> TestResult<Value> {
    targets
        .read_json(&format!(
            "SELECT jsonb_build_object(
                'name', t.name, 'slug', t.slug,
                'rows', (SELECT count(*) FROM inventory_tag_object_type s WHERE s.tag_id=t.id),
                'distinct', (SELECT count(DISTINCT s.content_type_id) FROM inventory_tag_object_type s
                    WHERE s.tag_id=t.id),
                'tokens', (SELECT coalesce(jsonb_agg(c.app_label || '.' || c.model ORDER BY c.app_label || '.' || c.model), '[]'::jsonb)
                    FROM inventory_tag_object_type s JOIN inventory_content_type c ON c.id=s.content_type_id
                    WHERE s.tag_id=t.id)
             ) FROM inventory_tag t WHERE t.id='{local}'"
        ))
        .await
}

/// Sorted stock `app.model` tokens of one Tag scope list.
fn scope_tokens(value: &Value) -> Vec<String> {
    let mut tokens: Vec<String> = value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    tokens.sort_unstable();
    tokens
}

async fn stock_pull_round_trip(
    fixture: &Fixture,
    targets: &Targets<'_>,
    netbox: &Endpoint,
    product: &Endpoint,
    scrape: &Endpoint,
) -> TestResult {
    let marker = format!("manufacturer-{}", Uuid::new_v4().simple());
    let provider_body = product
        .post(
            "/api/v1/providers",
            201,
            Some(&json!({
                "name": marker, "provider_type": "netbox", "is_enabled": true, "bootstrap": false,
                "config": {
                    "base_url": NETBOX_INTERNAL,
                    "api_token": &fixture.netbox_token,
                    "page_size": 100,
                    "sync_mode": "pull_only",
                }
            })),
        )
        .await?;
    require(
        provider_body["is_enabled"] == true && provider_body["config"]["sync_mode"] == "pull_only",
        "wrong fixture manufacturer source mode",
    )?;
    let provider = id(&provider_body["id"])?;
    let principal = product
        .get(&format!("/api/v1/providers/{provider}/service-principal"))
        .await?;
    require(
        principal["status"] == "active",
        "manufacturer source principal is not active",
    )?;
    let domain = id(&principal["domain_id"])?;
    let mapping = map_pull_catalogue(product, provider, &format!("{marker}-pull")).await?;

    let old = format!("{marker}-old");
    let new = format!("{marker}-new");
    let comments = format!("{marker}-comments");
    let created = netbox
        .send(
            Method::POST,
            "/api/dcim/manufacturers/",
            201,
            Some(&json!({
                "name": marker, "slug": marker, "description": old, "comments": comments,
            })),
        )
        .await?;
    let created = json_body(created).await?;
    let remote = numeric_id(&created["id"])?;
    require(
        created["slug"] == marker && created["description"] == old,
        "NetBox did not return the created Manufacturer",
    )?;
    let listed = netbox.get("/api/dcim/manufacturers/?limit=10").await?;
    require(
        listed["count"] == 1
            && listed["results"]
                .as_array()
                .is_some_and(|rows| rows.len() == 1 && rows[0]["id"] == json!(remote)),
        "the stock source does not hold exactly the synthetic Manufacturer",
    )?;

    let device_model = format!("{marker}-model");
    let device_slug = format!("{marker}-dt");
    let created = netbox
        .send(
            Method::POST,
            "/api/dcim/device-types/",
            201,
            Some(&json!({
                "manufacturer": remote,
                "model": device_model,
                "slug": device_slug,
                "part_number": format!("{marker}-pn"),
                "u_height": 1,
                "description": old,
            })),
        )
        .await?;
    let created = json_body(created).await?;
    let device_remote = numeric_id(&created["id"])?;
    require(
        created["slug"] == device_slug
            && created["description"] == old
            && remote_relation(&created["manufacturer"]) == Some(remote),
        "NetBox did not return the created DeviceType for the fixture Manufacturer",
    )?;
    let listed = netbox.get("/api/dcim/device-types/?limit=10").await?;
    require(
        listed["count"] == 1
            && listed["results"]
                .as_array()
                .is_some_and(|rows| rows.len() == 1 && rows[0]["id"] == json!(device_remote)),
        "the stock source does not hold exactly the synthetic DeviceType",
    )?;

    // NetBox 4.7.1 `TagSerializer.object_types` is a writable content-type list
    // limited to taggable models; both scopes below are taggable stock models.
    let tag_name = format!("{marker}-tag");
    let created = netbox
        .send(
            Method::POST,
            "/api/extras/tags/",
            201,
            Some(&json!({
                "name": tag_name, "slug": tag_name, "object_types": ["dcim.site"],
            })),
        )
        .await?;
    let created = json_body(created).await?;
    let tag_remote = numeric_id(&created["id"])?;
    require(
        created["slug"] == tag_name && scope_tokens(&created["object_types"]) == ["dcim.site"],
        "NetBox did not return the created Tag with its one stock object type",
    )?;

    let before_first = metrics(scrape).await?;
    pull_catalogue(product, provider, &mapping, &before_first, scrape).await?;
    let binding = unique_binding(
        targets,
        domain,
        MANUFACTURER_SOURCE,
        MANUFACTURER_TARGET,
        remote,
    )
    .await?;
    let local_id = id(&binding["local_id"])?;
    let local_path = format!("/api/v1/inventory/manufacturers/{local_id}");
    let local = product.get(&local_path).await?;
    require(
        local["id"] == local_id.to_string() && local["description"] == old,
        "the pull did not create the bound Manufacturer with the old description",
    )?;
    let changes = object_changes(netbox, "dcim.manufacturer", remote).await?;
    require(
        changes.len() == 1 && object_change_action(&changes[0]) == Some("create"),
        "the first pull changed the stock source",
    )?;

    let device_binding = unique_binding(
        targets,
        domain,
        DEVICE_TYPE_SOURCE,
        DEVICE_TYPE_TARGET,
        device_remote,
    )
    .await?;
    let device_local = id(&device_binding["local_id"])?;
    let device_path = format!("/api/v1/inventory/device_types/{device_local}");
    let local_device = product.get(&device_path).await?;
    require(
        local_device["id"] == device_local.to_string()
            && local_device["manufacturer_id"] == local_id.to_string()
            && local_device["model"] == device_model
            && local_device["slug"] == device_slug
            && local_device["description"] == old,
        "the pull did not create the DeviceType bound to the pulled Manufacturer",
    )?;
    let native = device_type_row(targets, device_local).await?;
    require(
        native["manufacturer_id"] == local_id.to_string() && native["description"] == old,
        "the native DeviceType row does not carry the bound Manufacturer UUID",
    )?;
    let device_changes = object_changes(netbox, DEVICE_TYPE_CONTENT_TYPE, device_remote).await?;
    require(
        device_changes.len() == 1 && object_change_action(&device_changes[0]) == Some("create"),
        "the first pull changed the stock DeviceType",
    )?;

    let tag_binding = unique_binding(targets, domain, TAG_SOURCE, TAG_TARGET, tag_remote).await?;
    let tag_local = id(&tag_binding["local_id"])?;
    let scopes = tag_row(targets, tag_local).await?;
    require(
        scopes["name"] == tag_name
            && scopes["slug"] == tag_name
            && scopes["rows"] == 1
            && scopes["distinct"] == 1
            && scopes["tokens"] == json!(["dcim.site"]),
        "the pull did not bind the Tag to exactly its one stock object type",
    )?;
    let tag_changes = object_changes(netbox, "extras.tag", tag_remote).await?;
    require(
        tag_changes.len() == 1 && object_change_action(&tag_changes[0]) == Some("create"),
        "the first pull changed the stock Tag",
    )?;

    let edit = netbox
        .send(
            Method::PATCH,
            &format!("/api/dcim/manufacturers/{remote}/"),
            200,
            Some(&json!({"description": new})),
        )
        .await?;
    let request = Uuid::parse_str(&one_header(&edit, HeaderName::from_static("x-request-id"))?)
        .map_err(|_| "invalid stock NetBox edit request ID")?;
    let edited = json_body(edit).await?;
    require(
        edited["id"] == json!(remote) && edited["description"] == new,
        "the fixture edit did not change its own Manufacturer",
    )?;
    let request_text = request.to_string();
    let changes = object_changes(netbox, "dcim.manufacturer", remote).await?;
    require(
        changes.len() == 2
            && changes
                .iter()
                .filter(|change| object_change_action(change) == Some("create"))
                .count()
                == 1
            && changes
                .iter()
                .filter(|change| object_change_action(change) == Some("update"))
                .count()
                == 1,
        "the fixture edit did not add exactly one stock update",
    )?;
    let update = changes
        .iter()
        .find(|change| object_change_action(change) == Some("update"))
        .ok_or("missing fixture update ObjectChange")?;
    require(
        update["request_id"].as_str() == Some(request_text.as_str()),
        "the only stock update is not the fixture edit",
    )?;

    let device_edit = netbox
        .send(
            Method::PATCH,
            &format!("/api/dcim/device-types/{device_remote}/"),
            200,
            Some(&json!({"description": new})),
        )
        .await?;
    let device_request = Uuid::parse_str(&one_header(
        &device_edit,
        HeaderName::from_static("x-request-id"),
    )?)
    .map_err(|_| "invalid stock NetBox DeviceType edit request ID")?;
    let device_edited = json_body(device_edit).await?;
    require(
        device_edited["id"] == json!(device_remote)
            && device_edited["description"] == new
            && remote_relation(&device_edited["manufacturer"]) == Some(remote),
        "the fixture edit did not change its own DeviceType",
    )?;
    let device_request_text = device_request.to_string();
    let device_changes = object_changes(netbox, DEVICE_TYPE_CONTENT_TYPE, device_remote).await?;
    require(
        device_changes.len() == 2
            && device_changes
                .iter()
                .filter(|change| object_change_action(change) == Some("create"))
                .count()
                == 1
            && device_changes
                .iter()
                .filter(|change| object_change_action(change) == Some("update"))
                .count()
                == 1,
        "the fixture edit did not add exactly one stock DeviceType update",
    )?;
    let device_update = device_changes
        .iter()
        .find(|change| object_change_action(change) == Some("update"))
        .ok_or("missing fixture DeviceType update ObjectChange")?;
    require(
        device_update["request_id"].as_str() == Some(device_request_text.as_str()),
        "the only stock DeviceType update is not the fixture edit",
    )?;

    // The fixture adds one second supported scope and keeps the first; it never
    // removes a scope or sends an empty list.
    let tag_edit = netbox
        .send(
            Method::PATCH,
            &format!("/api/extras/tags/{tag_remote}/"),
            200,
            Some(&json!({"object_types": ["dcim.site", "dcim.device"]})),
        )
        .await?;
    let tag_request = Uuid::parse_str(&one_header(
        &tag_edit,
        HeaderName::from_static("x-request-id"),
    )?)
    .map_err(|_| "invalid stock NetBox Tag edit request ID")?;
    let tag_edited = json_body(tag_edit).await?;
    require(
        tag_edited["id"] == json!(tag_remote)
            && scope_tokens(&tag_edited["object_types"]) == ["dcim.device", "dcim.site"],
        "the fixture edit did not add the second stock Tag object type",
    )?;
    let tag_request_text = tag_request.to_string();
    let tag_changes = object_changes(netbox, "extras.tag", tag_remote).await?;
    require(
        tag_changes.len() == 2
            && tag_changes
                .iter()
                .filter(|change| object_change_action(change) == Some("create"))
                .count()
                == 1
            && tag_changes
                .iter()
                .filter(|change| object_change_action(change) == Some("update"))
                .count()
                == 1,
        "the fixture edit did not add exactly one stock Tag update",
    )?;
    let tag_update = tag_changes
        .iter()
        .find(|change| object_change_action(change) == Some("update"))
        .ok_or("missing fixture Tag update ObjectChange")?;
    require(
        tag_update["request_id"].as_str() == Some(tag_request_text.as_str()),
        "the only stock Tag update is not the fixture edit",
    )?;

    let outbound = source_outbound(targets, provider, MANUFACTURER_SOURCE).await?;
    require(
        outbound.as_array().is_some_and(Vec::is_empty),
        "the pull-only source queued an outbound Manufacturer update",
    )?;
    let outbound = source_outbound(targets, provider, DEVICE_TYPE_SOURCE).await?;
    require(
        outbound.as_array().is_some_and(Vec::is_empty),
        "the pull-only source queued an outbound DeviceType write",
    )?;
    let outbound = source_outbound(targets, provider, TAG_SOURCE).await?;
    require(
        outbound.as_array().is_some_and(Vec::is_empty),
        "the pull-only source queued an outbound Tag write",
    )?;
    let before_second = metrics(scrape).await?;
    pull_catalogue(product, provider, &mapping, &before_second, scrape).await?;
    let target = before_second
        .outbox_ticks
        .checked_add(2)
        .ok_or("outbox tick counter overflow")?;
    let settled = wait_for_outbox_tick(scrape, target).await?;
    require(
        settled.patches == before_second.patches
            && settled.successful_patches == before_second.successful_patches
            && settled.posts == before_second.posts
            && settled.deletes == before_second.deletes,
        "an outbox tick wrote to the pull-only source",
    )?;

    let rebound = unique_binding(
        targets,
        domain,
        MANUFACTURER_SOURCE,
        MANUFACTURER_TARGET,
        remote,
    )
    .await?;
    require(
        rebound["local_id"] == local_id.to_string(),
        "the second pull rebound the Manufacturer to another native row",
    )?;
    let local = product.get(&local_path).await?;
    require(
        local["id"] == local_id.to_string() && local["description"] == new,
        "the second pull did not apply the exact new description to the same native row",
    )?;
    let settled_source = netbox
        .get(&format!("/api/dcim/manufacturers/{remote}/"))
        .await?;
    require(
        settled_source["id"] == json!(remote) && settled_source["description"] == new,
        "Piping overwrote the stock Manufacturer row",
    )?;
    let changes = object_changes(netbox, "dcim.manufacturer", remote).await?;
    require(
        changes.len() == 2,
        "the second pull wrote to the stock source",
    )?;
    let outbound = source_outbound(targets, provider, MANUFACTURER_SOURCE).await?;
    require(
        outbound.as_array().is_some_and(Vec::is_empty),
        "the pull-only source queued an outbound Manufacturer update",
    )?;

    let device_rebound = unique_binding(
        targets,
        domain,
        DEVICE_TYPE_SOURCE,
        DEVICE_TYPE_TARGET,
        device_remote,
    )
    .await?;
    require(
        device_rebound["local_id"] == device_local.to_string(),
        "the second pull rebound the DeviceType to another native row",
    )?;
    let local_device = product.get(&device_path).await?;
    require(
        local_device["id"] == device_local.to_string()
            && local_device["manufacturer_id"] == local_id.to_string()
            && local_device["description"] == new,
        "the second pull did not keep the DeviceType relation or apply the new description",
    )?;
    let native = device_type_row(targets, device_local).await?;
    require(
        native["manufacturer_id"] == local_id.to_string() && native["description"] == new,
        "the second pull did not retain the native DeviceType relation",
    )?;
    let settled_device = netbox
        .get(&format!("/api/dcim/device-types/{device_remote}/"))
        .await?;
    require(
        settled_device["id"] == json!(device_remote)
            && settled_device["description"] == new
            && remote_relation(&settled_device["manufacturer"]) == Some(remote),
        "Piping overwrote the stock DeviceType row",
    )?;
    let device_changes = object_changes(netbox, DEVICE_TYPE_CONTENT_TYPE, device_remote).await?;
    require(
        device_changes.len() == 2,
        "the second pull wrote to the stock DeviceType",
    )?;
    let outbound = source_outbound(targets, provider, DEVICE_TYPE_SOURCE).await?;
    require(
        outbound.as_array().is_some_and(Vec::is_empty),
        "the second pull queued an outbound DeviceType write",
    )?;

    let tag_rebound = unique_binding(targets, domain, TAG_SOURCE, TAG_TARGET, tag_remote).await?;
    require(
        tag_rebound["local_id"] == tag_local.to_string(),
        "the second pull rebound the Tag to another native row",
    )?;
    let prior_scopes = tag_row(targets, tag_local).await?;
    require(
        prior_scopes["name"] == tag_name
            && prior_scopes["slug"] == tag_name
            && prior_scopes["rows"] == 2
            && prior_scopes["distinct"] == 2
            && prior_scopes["tokens"] == json!(["dcim.device", "dcim.site"]),
        "the second pull did not keep exactly the two unique stock Tag scopes",
    )?;
    let settled_tag = netbox
        .get(&format!("/api/extras/tags/{tag_remote}/"))
        .await?;
    require(
        settled_tag["id"] == json!(tag_remote)
            && scope_tokens(&settled_tag["object_types"]) == ["dcim.device", "dcim.site"],
        "Piping overwrote the stock Tag scope",
    )?;
    let tag_changes = object_changes(netbox, "extras.tag", tag_remote).await?;
    require(
        tag_changes.len() == 2,
        "the second pull wrote to the stock Tag",
    )?;
    let outbound = source_outbound(targets, provider, TAG_SOURCE).await?;
    require(
        outbound.as_array().is_some_and(Vec::is_empty),
        "the second pull queued an outbound Tag write",
    )?;

    let restriction = netbox
        .send(
            Method::PATCH,
            &format!("/api/extras/tags/{tag_remote}/"),
            200,
            Some(&json!({"object_types": ["dcim.device"]})),
        )
        .await?;
    let request = Uuid::parse_str(&one_header(
        &restriction,
        HeaderName::from_static("x-request-id"),
    )?)
    .map_err(|_| "invalid stock NetBox Tag restriction request ID")?;
    let restricted = json_body(restriction).await?;
    require(
        restricted["id"] == json!(tag_remote)
            && restricted["name"] == tag_name
            && restricted["slug"] == tag_name
            && scope_tokens(&restricted["object_types"]) == ["dcim.device"],
        "the fixture did not restrict the stock Tag to exactly dcim.device",
    )?;
    let restriction_changes = object_changes(netbox, "extras.tag", tag_remote).await?;
    let request_text = request.to_string();
    require(
        restriction_changes.len() == 3
            && restriction_changes
                .iter()
                .filter(|change| object_change_action(change) == Some("create"))
                .count()
                == 1
            && restriction_changes
                .iter()
                .filter(|change| object_change_action(change) == Some("update"))
                .count()
                == 2
            && restriction_changes
                .iter()
                .filter(|change| {
                    object_change_action(change) == Some("update")
                        && change["request_id"].as_str() == Some(request_text.as_str())
                })
                .count()
                == 1,
        "the restriction did not produce exactly one associated stock Tag update",
    )?;

    let before_restriction_pull = metrics(scrape).await?;
    pull_catalogue(
        product,
        provider,
        &mapping,
        &before_restriction_pull,
        scrape,
    )
    .await?;
    let target = metrics(scrape)
        .await?
        .outbox_ticks
        .checked_add(2)
        .ok_or("outbox tick counter overflow")?;
    let settled = wait_for_outbox_tick(scrape, target).await?;
    require(
        settled.patches == before_restriction_pull.patches
            && settled.successful_patches == before_restriction_pull.successful_patches
            && settled.posts == before_restriction_pull.posts
            && settled.deletes == before_restriction_pull.deletes,
        "an outbox tick wrote after the Tag scope restriction",
    )?;
    let rebound = unique_binding(targets, domain, TAG_SOURCE, TAG_TARGET, tag_remote).await?;
    require(
        rebound["local_id"] == tag_local.to_string(),
        "the restriction pull rebound the Tag to another native row",
    )?;
    // The pull sees a shorter list, not the stock PATCH or proof that the list is complete.
    require(
        tag_row(targets, tag_local).await? == prior_scopes,
        "an unproven omission changed the native Tag scopes",
    )?;
    let outbound = source_outbound(targets, provider, TAG_SOURCE).await?;
    require(
        outbound.as_array().is_some_and(Vec::is_empty),
        "the restriction pull queued an outbound Tag write",
    )?;
    let settled_tag = netbox
        .get(&format!("/api/extras/tags/{tag_remote}/"))
        .await?;
    require(
        settled_tag["id"] == json!(tag_remote)
            && settled_tag["name"] == tag_name
            && settled_tag["slug"] == tag_name
            && scope_tokens(&settled_tag["object_types"]) == ["dcim.device"],
        "Piping overwrote the restricted stock Tag",
    )?;
    require(
        object_changes(netbox, "extras.tag", tag_remote).await? == restriction_changes,
        "the restriction pull changed the stock Tag ObjectChanges",
    )
}
