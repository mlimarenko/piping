use axum::{Router, http::StatusCode};
use piping_backend::app::{AppState, build_router};
use piping_backend::contexts::playbooks::infrastructure::persistence::PlaybookRepository;
use piping_inventory_domain::access_control::domain::{Action, ResourceType};
use piping_inventory_domain::config::ApprovedPlaybookLaunchConfig;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Fixture, common, seed, seed_managed_members};
use common::execution_image_resolver::ExecutionImageResolver;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

const PREVIEW_TOOL: &str = "piping.playbooks.preview_approved_job_template";
const LAUNCH_TOOL: &str = "piping.playbooks.launch_approved_job_template";

async fn post(
    app: &Router,
    uri: &str,
    body: Value,
    pat: Option<&str>,
    cookie: Option<&str>,
) -> Result<(StatusCode, Value)> {
    let (status, body) =
        common::request_with_auth(app, "POST", uri, Some(&body.to_string()), cookie, pat).await?;
    Ok((status, serde_json::from_slice(&body)?))
}

fn mcp_call(tool: &str, template_id: Uuid, body: Value) -> Value {
    json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
        "name":tool,"arguments":{"path_params":{"id":template_id},"body":body}
    }})
}

async fn mint_pat(
    app: &Router,
    cookie: &str,
    scopes: &Value,
    name: &str,
) -> Result<(Uuid, String)> {
    let (status, response) = post(
        app,
        "/api/v1/user/settings/api-tokens",
        json!({"name":name,"scopes":scopes}),
        None,
        Some(cookie),
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!(
            "fixture PAT issuance ({name}): {status} {}",
            response["message"].as_str().unwrap_or("no error message")
        )
        .into());
    }
    let id = serde_json::from_value(response["id"].clone())?;
    let value = response["token_value"]
        .as_str()
        .ok_or("missing fixture PAT")?;
    Ok((id, value.to_owned()))
}

async fn insert_policy(
    f: &Fixture,
    name: &str,
    effect: &str,
    resource_type: &ResourceType,
    resource: &str,
    actions: &[Action],
) -> Result {
    sqlx::query("INSERT INTO rbac_policy (name,effect,actions,resource_types,subjects,resources) VALUES ($1,$2,$3,$4,$5,$6)")
        .bind(name)
        .bind(effect)
        .bind(json!(actions))
        .bind(json!([resource_type]))
        .bind(json!([format!("user:{}", f.delegator)]))
        .bind(json!([resource]))
        .execute(&f.pool)
        .await?;
    Ok(())
}

async fn invalidate_policies(state: &AppState) -> Result {
    let mut redis = state.redis.clone();
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut redis)
        .await?;
    Ok(())
}

async fn manual_group_count(f: &Fixture) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM playbook_run_group WHERE template_id=$1 AND trigger_kind='manual'",
    )
    .bind(f.template_id)
    .fetch_one(&f.pool)
    .await?)
}

async fn select_revision(f: &Fixture, revision: Uuid) -> Result {
    sqlx::query("UPDATE playbook_job_template SET revision_selection=$2 WHERE id=$1")
        .bind(f.template_id)
        .bind(json!({"kind":"fixed","revision_id":revision}))
        .execute(&f.pool)
        .await?;
    Ok(())
}

async fn set_fixture_parameters(f: &Fixture, values: &Value) -> Result {
    sqlx::query(
        "UPDATE playbook_job_template SET options=jsonb_set(options,'{extra_vars}',$2) WHERE id=$1",
    )
    .bind(f.template_id)
    .bind(values)
    .execute(&f.pool)
    .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires fresh isolated PostgreSQL and Redis; no worker is started"]
async fn approval_binds_exact_prepared_single_target_before_enqueue() -> Result {
    let resolver = ExecutionImageResolver::start().await?;
    let initial =
        common::build_test_app_state_with(|settings| resolver.configure(settings)).await?;
    let unpinned_app = build_router(initial.clone());
    let f = seed(false).await?;
    let other_target = seed_managed_members(&f).await?;
    let fixture_values = json!({"label":"synthetic-original"});
    sqlx::query("UPDATE playbook_job_template SET vars_schema=$2, options=jsonb_set(options,'{secret_refs}','{}') WHERE id=$1")
        .bind(f.template_id)
        .bind(json!({"kind":"inline","schema":{"type":"object","properties":{"label":{"type":"string"}}}}))
        .execute(&f.pool)
        .await?;
    set_fixture_parameters(&f, &fixture_values).await?;
    let username: String = sqlx::query_scalar("SELECT username FROM identity_user WHERE id=$1")
        .bind(f.delegator)
        .fetch_one(&f.pool)
        .await?;
    sqlx::query("INSERT INTO auth_user_credential (user_id,password_hash,password_changed_at) SELECT $1,c.password_hash,now() FROM auth_user_credential c JOIN identity_user u ON u.id=c.user_id WHERE u.username=$2")
        .bind(f.delegator)
        .bind(common::TEST_ADMIN_USERNAME)
        .execute(&f.pool)
        .await?;
    let cookie =
        common::login_and_get_cookie(&unpinned_app, &username, common::TEST_ADMIN_PASSWORD)
            .await
            .ok_or("fixture user login failed")?;
    let template = f.template_id.to_string();
    let target_set = f.target_set_id.to_string();
    let target_resource = format!("connection_target:{}", f.fixed_target);
    let other_resource = format!("connection_target:{other_target}");
    let grants: [(&ResourceType, &str, &[Action]); 4] = [
        (
            &ResourceType::PlaybookJobTemplate,
            &template,
            &[Action::Read, Action::Execute, Action::ExecuteNative],
        ),
        (
            &ResourceType::PlaybookTargetSet,
            &target_set,
            &[Action::Read],
        ),
        (
            &ResourceType::ConnectionTarget,
            &target_resource,
            &[Action::Connect, Action::DelegateCredentials],
        ),
        (
            &ResourceType::ConnectionTarget,
            &other_resource,
            &[Action::Connect, Action::DelegateCredentials],
        ),
    ];
    let mut scopes = Vec::new();
    for (i, (kind, resource, actions)) in grants.into_iter().enumerate() {
        insert_policy(
            &f,
            &format!("approval-{}-{i}", f.delegator),
            "allow",
            kind,
            resource,
            actions,
        )
        .await?;
        scopes.extend(actions.iter().map(|action| {
            let resource_pattern = if *kind == ResourceType::PlaybookJobTemplate
                && *action == Action::Read
            {
                format!("playbook_job_template:{resource}")
            } else {
                resource.to_owned()
            };
            json!({"action":action.as_str(),"resource_type":kind.as_str(),"resource_pattern":resource_pattern})
        }));
    }
    invalidate_policies(&initial).await?;
    let scopes = json!(scopes);
    let (pat_id, pat) = mint_pat(&unpinned_app, &cookie, &scopes, "approved").await?;
    let (alternate_id, alternate) = mint_pat(&unpinned_app, &cookie, &scopes, "alternate").await?;
    let other_cookie = common::login_and_get_cookie(
        &unpinned_app,
        common::TEST_ADMIN_USERNAME,
        common::TEST_ADMIN_PASSWORD,
    )
    .await
    .ok_or("second fixture user login failed")?;
    let (_, other_user_pat) = mint_pat(&unpinned_app, &other_cookie, &scopes, "other-user").await?;
    let template_url = format!("/api/v1/playbooks/job-templates/{}", f.template_id);
    let preview_url = format!("{template_url}/launch-preview");
    let launch_url = format!("{template_url}/launch-approved");
    let legacy_url = format!("{template_url}/launch");
    let preview_request = || json!({"target_id":f.fixed_target});
    assert_eq!(
        post(
            &unpinned_app,
            &preview_url,
            preview_request(),
            Some(&pat),
            None
        )
        .await?
        .0,
        StatusCode::FORBIDDEN,
        "unset identity binding does not enable the restricted surface",
    );
    let mut pinned = (*initial.settings).clone();
    pinned.playbook_runtime.approved_launch = Some(ApprovedPlaybookLaunchConfig {
        user_id: f.delegator,
        api_token_id: pat_id,
        template_id: f.template_id,
        target_id: f.fixed_target,
    });
    let state = AppState::build(
        pinned.into(),
        initial.db_pool.clone(),
        initial.redis.clone(),
    )
    .await?;
    let app = build_router(state.clone());
    let (status, preview) = post(&app, &preview_url, preview_request(), Some(&pat), None).await?;
    assert_eq!(status, StatusCode::OK, "REST preview");
    let digest = preview["launch_digest"]
        .as_str()
        .ok_or("missing fingerprint")?;
    assert_eq!(preview.as_object().map(serde_json::Map::len), Some(1));
    let (status, response) = post(
        &app,
        "/api/v1/mcp",
        mcp_call(PREVIEW_TOOL, f.template_id, preview_request()),
        Some(&pat),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let preview_result = &response["result"]["structuredContent"];
    assert_eq!(preview_result["status"], 200, "MCP preview");
    assert!(
        preview_result["body"] == preview,
        "MCP and REST must return the same opaque digest"
    );
    assert_eq!(manual_group_count(&f).await?, 0, "preview did not queue");

    let approved = || json!({"target_id":f.fixed_target,"expected_launch_digest":digest});
    let mut rotated = (*state.settings).clone();
    rotated.playbook_runtime.approved_launch = Some(ApprovedPlaybookLaunchConfig {
        user_id: f.delegator,
        api_token_id: alternate_id,
        template_id: f.template_id,
        target_id: f.fixed_target,
    });
    let rotated_app = build_router(
        AppState::build(rotated.into(), state.db_pool.clone(), state.redis.clone()).await?,
    );
    assert_eq!(
        post(
            &rotated_app,
            &launch_url,
            approved(),
            Some(&alternate),
            None
        )
        .await?
        .0,
        StatusCode::CONFLICT,
        "the current dedicated PAT cannot reuse its predecessor's fingerprint",
    );
    assert_eq!(manual_group_count(&f).await?, 0);
    for (label, body, bearer, session, expected) in [
        (
            "missing digest",
            preview_request(),
            Some(pat.as_str()),
            None,
            StatusCode::BAD_REQUEST,
        ),
        (
            "malformed digest",
            json!({"target_id":f.fixed_target,"expected_launch_digest":"invalid"}),
            Some(pat.as_str()),
            None,
            StatusCode::BAD_REQUEST,
        ),
        (
            "override",
            json!({"target_id":f.fixed_target,"expected_launch_digest":digest,"overrides":{}}),
            Some(pat.as_str()),
            None,
            StatusCode::BAD_REQUEST,
        ),
        (
            "other authorized target",
            json!({"target_id":other_target,"expected_launch_digest":digest}),
            Some(pat.as_str()),
            None,
            StatusCode::FORBIDDEN,
        ),
        (
            "other PAT",
            approved(),
            Some(alternate.as_str()),
            None,
            StatusCode::FORBIDDEN,
        ),
        (
            "other principal",
            approved(),
            Some(other_user_pat.as_str()),
            None,
            StatusCode::FORBIDDEN,
        ),
        (
            "session",
            approved(),
            None,
            Some(cookie.as_str()),
            StatusCode::FORBIDDEN,
        ),
    ] {
        assert_eq!(
            post(&app, &launch_url, body, bearer, session).await?.0,
            expected,
            "{label}"
        );
        assert_eq!(manual_group_count(&f).await?, 0, "{label} did not queue");
    }
    let legacy_body = || json!({"target_ids":[f.fixed_target]});
    assert_eq!(
        post(&app, &legacy_url, legacy_body(), Some(&pat), None)
            .await?
            .0,
        StatusCode::FORBIDDEN,
        "legacy REST cannot skip the required approval",
    );
    let (_, response) = post(
        &app,
        "/api/v1/mcp",
        mcp_call(
            "piping.playbooks.launch_job_template",
            f.template_id,
            legacy_body(),
        ),
        Some(&pat),
        None,
    )
    .await?;
    assert_eq!(
        response["result"]["structuredContent"]["status"], 403,
        "legacy MCP denied"
    );
    assert_eq!(manual_group_count(&f).await?, 0);

    let original_revision: Uuid = sqlx::query_scalar(
        "SELECT (revision_selection->>'revision_id')::uuid FROM playbook_job_template WHERE id=$1",
    )
    .bind(f.template_id)
    .fetch_one(&f.pool)
    .await?;
    let changed_revision = Uuid::now_v7();
    // Keep the tree identical to prove revision identity is pinned independently of its contents.
    sqlx::query("INSERT INTO playbook_project_revision (revision_id,project_id,tree_sha256,entries) SELECT $2,project_id,tree_sha256,entries FROM playbook_project_revision WHERE revision_id=$1")
        .bind(original_revision).bind(changed_revision).execute(&f.pool).await?;
    select_revision(&f, changed_revision).await?;
    assert_eq!(
        post(&app, &launch_url, approved(), Some(&pat), None)
            .await?
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        manual_group_count(&f).await?,
        0,
        "changed revision did not queue"
    );
    select_revision(&f, original_revision).await?;
    set_fixture_parameters(&f, &json!({"label":"synthetic-changed"})).await?;
    assert_eq!(
        post(&app, &launch_url, approved(), Some(&pat), None)
            .await?
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        manual_group_count(&f).await?,
        0,
        "changed parameter did not queue"
    );
    set_fixture_parameters(&f, &fixture_values).await?;

    let deny = format!("approval-target-deny-{}", f.delegator);
    insert_policy(
        &f,
        &deny,
        "deny",
        &ResourceType::ConnectionTarget,
        &target_resource,
        &[Action::DelegateCredentials],
    )
    .await?;
    invalidate_policies(&state).await?;
    assert_eq!(
        post(&app, &launch_url, approved(), Some(&pat), None)
            .await?
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        manual_group_count(&f).await?,
        0,
        "live RBAC denial did not queue"
    );
    sqlx::query("DELETE FROM rbac_policy WHERE name=$1")
        .bind(deny)
        .execute(&f.pool)
        .await?;
    invalidate_policies(&state).await?;
    let set_pat_target = |from: String, to: String| {
        sqlx::query("UPDATE auth_user_api_token_scope SET resource_pattern=$3 WHERE token_id=$1 AND action=$4 AND resource_pattern=$2")
            .bind(pat_id).bind(from).bind(to)
            .bind(Action::DelegateCredentials.as_str().to_ascii_uppercase())
            .execute(&f.pool)
    };
    let ungranted = format!("connection_target:{}", Uuid::now_v7());
    assert_eq!(
        set_pat_target(target_resource.clone(), ungranted.clone())
            .await?
            .rows_affected(),
        1,
        "fixture changed exactly the pinned target scope"
    );
    assert_eq!(
        post(&app, &launch_url, approved(), Some(&pat), None)
            .await?
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        manual_group_count(&f).await?,
        0,
        "live PAT ceiling denial did not queue"
    );
    assert_eq!(
        set_pat_target(ungranted, target_resource)
            .await?
            .rows_affected(),
        1
    );

    let (status, response) = post(
        &app,
        "/api/v1/mcp",
        mcp_call(LAUNCH_TOOL, f.template_id, approved()),
        Some(&pat),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let launch_result = &response["result"]["structuredContent"];
    assert_eq!(
        launch_result["status"], 201,
        "MCP launch invoked the restricted REST handler"
    );
    let group_id: Uuid = serde_json::from_value(launch_result["body"]["group_id"].clone())?;
    assert_eq!(
        launch_result["body"],
        json!({"group_id":group_id,"status":"queued"})
    );
    assert_eq!(
        manual_group_count(&f).await?,
        1,
        "one approved group persisted"
    );
    let status_uri = format!("{template_url}/run-groups/{group_id}/status");
    let (status, body) =
        common::request_with_auth(&app, "GET", &status_uri, None, None, Some(&pat)).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&body)?,
        launch_result["body"]
    );
    let queued = f
        .repo
        .get_run_group_with_runs(group_id, 2)
        .await?
        .ok_or("queued group missing")?;
    let group = queued.run_group;
    assert_eq!(group.requested_by_user_id, Some(f.delegator));
    let queued_pat: Option<Uuid> =
        sqlx::query_scalar("SELECT requested_by_api_token_id FROM playbook_run_group WHERE id=$1")
            .bind(group_id)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(queued_pat, Some(pat_id));
    assert_eq!(group.status.as_str(), "queued");
    assert_eq!(group.launch_spec.revision_id, original_revision);
    assert_eq!(group.launch_spec.options.extra_vars, fixture_values);
    assert_eq!(group.launch_spec.targets.len(), 1);
    assert_eq!(group.launch_spec.targets[0].target_id, Some(f.fixed_target));
    assert_eq!(queued.runs.len(), 1);
    assert_eq!(queued.runs[0].status.as_str(), "queued");
    Ok(())
}
