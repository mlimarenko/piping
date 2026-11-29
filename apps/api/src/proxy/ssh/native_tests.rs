use super::*;
use serde_json::json;

#[derive(Deserialize)]
struct Fixture {
    direct_host: String,
    bastion_host: String,
    target_host: String,
    port: u16,
    username: String,
    target_key_path: PathBuf,
    bastion_key_path: PathBuf,
    known_hosts_lines: Vec<String>,
    echo_host: String,
    echo_port: u16,
}

impl Fixture {
    async fn load() -> Self {
        let path = std::env::var_os("PIPING_SSH_NATIVE_FIXTURE")
            .expect("set PIPING_SSH_NATIVE_FIXTURE to the private isolated SSH fixture");
        let bytes = tokio::fs::read(path).await.expect("read native fixture");
        let fixture: Self = serde_json::from_slice(&bytes).expect("parse native fixture");
        for host in [
            &fixture.direct_host,
            &fixture.bastion_host,
            &fixture.target_host,
        ] {
            let ip: IpAddr = host.parse().expect("fixture endpoints must be IP literals");
            assert!(
                match ip {
                    IpAddr::V4(ip) => ip.is_private() || ip.is_loopback(),
                    IpAddr::V6(ip) => ip.is_unique_local() || ip.is_loopback(),
                },
                "native fixture requires isolated private endpoints"
            );
        }
        fixture
    }

    async fn payload(&self, jump: bool) -> Value {
        let key = tokio::fs::read_to_string(&self.target_key_path)
            .await
            .expect("read fixture target key");
        let mut payload = json!({
            "connection_type": "ssh",
            "host": if jump { &self.target_host } else { &self.direct_host },
            "port": self.port,
            "timeout": 10,
            "credentials": { "username": self.username, "private_key": key },
            "known_hosts_lines": self.known_hosts_lines,
            "options": { "openssh": {
                "ServerAliveInterval": "7",
                "ServerAliveCountMax": "2",
                "Compression": "yes",
                "TCPKeepAlive": "no",
                "RequestTTY": "no",
                "SetEnv": "PIP636_TEST=environment",
                "RemoteCommand": "echo __PIP636_REMOTE_${PIP636_TEST}__; exec /bin/sh"
            } }
        });
        if jump {
            let key = tokio::fs::read_to_string(&self.bastion_key_path)
                .await
                .expect("read fixture bastion key");
            payload["jump"] = json!([{
                "host": self.bastion_host, "port": self.port,
                "timeout": 7,
                "credentials": { "username": self.username, "private_key": key },
                "options": { "openssh": { "Compression": "yes", "ServerAliveInterval": "9" } }
            }]);
        }
        payload
    }
}

struct RuntimeGuard(Arc<SshSession>);

impl Drop for RuntimeGuard {
    fn drop(&mut self) {
        let _ = self.0.input_tx.try_send(SshRuntimeInput::Shutdown);
    }
}

async fn wait_ready(session: &SshSession) {
    let mut ready = session.ready_receiver();
    let mut terminal = session.terminal_receiver();
    timeout(Duration::from_secs(15), async {
        while !*ready.borrow() {
            tokio::select! {
                result = ready.changed() => result.expect("readiness watch"),
                _ = terminal.changed() => panic!("SSH ended before authentication and readiness"),
            }
        }
    })
    .await
    .expect("native SSH readiness timeout");
}

async fn shutdown_fixture(session: &SshSession) {
    let mut terminal = session.terminal_receiver();
    // shutdown() only queues the signal; dropping Tokio sooner can strand a PTY read.
    timeout(Duration::from_secs(15), async {
        session.shutdown().await;
        terminal
            .wait_for(|state| state.is_some())
            .await
            .expect("native SSH terminal watch");
    })
    .await
    .expect("native SSH shutdown timeout");
}

async fn wait_output(session: &SshSession, needle: &[u8]) {
    let mut output = session.output_tx.subscribe();
    let mut bytes: Vec<u8> = session
        .history_snapshot()
        .await
        .into_iter()
        .flat_map(|chunk| chunk.bytes)
        .collect();
    timeout(Duration::from_secs(10), async {
        while !bytes.windows(needle.len()).any(|part| part == needle) {
            let chunk = output.recv().await.expect("native terminal output");
            bytes.extend_from_slice(&chunk.bytes);
            assert!(
                bytes.len() < 64 * 1024,
                "native terminal produced unexpected output"
            );
        }
    })
    .await
    .expect("native terminal output timeout");
}

fn exec_request(command: &str) -> AgentSshExecRequest {
    AgentSshExecRequest {
        command: command.to_owned(),
        timeout: Duration::from_secs(10),
        max_bytes_per_stream: 4096,
        stdin: None,
    }
}

#[tokio::test]
async fn native_parser_rejects_an_unavailable_algorithm_without_connecting() {
    let options = BTreeMap::from([("Ciphers".to_owned(), "not-an-ssh-cipher".to_owned())]);
    assert!(matches!(
        validate_native_ssh_options(&options).await,
        Err(AppError::Validation(_))
    ));
    let options = BTreeMap::from([
        ("IPQoS".to_owned(), "af21 cs1".to_owned()),
        ("SetEnv".to_owned(), "\"PIP636_TEST=two words\"".to_owned()),
    ]);
    validate_native_ssh_options(&options)
        .await
        .expect("native OpenSSH syntax");
}

#[tokio::test]
async fn explicit_auth_options_override_password_defaults_and_disable_ambient_identities() {
    let launch = extract_ssh_launch_config(&json!({
        "connection_type": "ssh",
        "host": "127.0.0.1", "port": 22,
        "credentials": { "username": "operator", "password": "  fixture value  " },
        "options": { "openssh": {
            "PreferredAuthentications": "publickey,password",
            "NumberOfPasswordPrompts": "2"
        }}
    }))
    .expect("SSH launch config");
    assert_eq!(
        normalized_ssh_password(&launch).as_deref(),
        Some("  fixture value  ")
    );
    let material = create_ssh_session_material()
        .await
        .expect("native material");
    write_seed_file(&job_known_hosts_path(&material.dir), &[]).expect("seed managed trust");
    let keys = write_ssh_session_key_files(&material, &launch)
        .await
        .expect("key material");
    let command =
        build_interactive_ssh_command(&material, &launch, &keys, launch.password.as_deref(), 10)
            .await
            .expect("SSH command");
    let output = Command::new("ssh")
        .arg("-G")
        .args(command.as_std().get_args())
        .current_dir(&material.dir)
        .output()
        .await
        .expect("native effective SSH settings");
    cleanup_ssh_session_material(&material).await;
    assert!(output.status.success(), "native SSH parser failed");
    let settings = String::from_utf8(output.stdout).expect("native SSH settings are text");
    for expected in [
        "preferredauthentications publickey,password",
        "numberofpasswordprompts 2",
        "identityfile none",
        "identityagent none",
        "identitiesonly yes",
    ] {
        assert!(
            settings.lines().any(|line| line == expected),
            "missing native setting: {expected}"
        );
    }
    assert!(settings.lines().any(|line| matches!(
        line,
        "pubkeyauthentication true" | "pubkeyauthentication yes"
    )));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an explicitly selected isolated sshd fixture"]
async fn native_direct_and_jump_apply_session_options_and_keep_mux_helpers_separate() {
    let fixture = Fixture::load().await;
    for jump in [false, true] {
        let payload = fixture.payload(jump).await;
        let metrics = Arc::new(RwLock::new(ConnectionMetricsState::default()));
        let connection_id = Uuid::now_v7();
        let session = start_ssh_session_runtime(connection_id, &payload, metrics.clone())
            .await
            .expect("spawn native SSH runtime");
        let _guard = RuntimeGuard(session.clone());
        wait_ready(&session).await;
        wait_output(&session, b"__PIP636_REMOTE_environment__").await;
        session
            .input_tx
            .send(SshRuntimeInput::Bytes(
                b"echo __PIP636_\"\"TERMINAL_OK__\n".to_vec(),
            ))
            .await
            .expect("native terminal input");
        wait_output(&session, b"__PIP636_TERMINAL_OK__").await;

        let control = session.control_path().expect("native control socket");
        let result = run_ssh_exec_runtime(
            connection_id,
            &payload,
            metrics,
            exec_request("printf PIP636_MUX_OK"),
            SshProcessMetricsMode::Sidecar,
            Some(control.clone()),
        )
        .await
        .expect("mux command executes");
        assert!(result.success, "native mux command failed");
        assert_eq!(result.stdout.bytes, b"PIP636_MUX_OK");
        let mut terminal = session.terminal_receiver();
        shutdown_fixture(&session).await;
        timeout(Duration::from_secs(5), async {
            while terminal.borrow().is_none() {
                terminal.changed().await.expect("native shutdown watch");
            }
        })
        .await
        .expect("native runtime cleanup timeout");
        assert!(
            !Path::new(&control).exists(),
            "native control socket survived shutdown"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an explicitly selected isolated sshd fixture"]
async fn native_jump_rejects_the_wrong_bastion_identity() {
    let fixture = Fixture::load().await;
    let mut payload = fixture.payload(true).await;
    payload["options"] = json!({ "openssh": { "Compression": "yes" } });
    payload["jump"][0]["credentials"]["private_key"] =
        payload["credentials"]["private_key"].clone();
    let result = ssh_exec_payload(payload, exec_request("printf MUST_NOT_CONNECT")).await;
    assert!(
        result.is_err() || result.is_ok_and(|result| !result.success),
        "a wrong bastion identity unexpectedly reached the target"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an explicitly selected isolated sshd fixture"]
async fn native_accept_new_cannot_bypass_a_changed_target_pin() {
    let fixture = Fixture::load().await;
    let mut payload = fixture.payload(false).await;
    payload["options"] = json!({ "openssh": { "StrictHostKeyChecking": "accept-new" } });
    let other_key = fixture
        .known_hosts_lines
        .iter()
        .find_map(|line| {
            let (host, key) = line.split_once(' ')?;
            (host == fixture.bastion_host).then_some(key)
        })
        .expect("fixture bastion pin");
    payload["known_hosts_lines"] = json!([format!("{} {other_key}", fixture.direct_host)]);
    let result = ssh_exec_payload(payload, exec_request("printf MUST_NOT_CONNECT")).await;
    assert!(
        result.is_err() || result.is_ok_and(|result| !result.success),
        "accept-new unexpectedly bypassed a changed host key"
    );
}

/// Exercises the production Desktop listener and proxy stream transport together.
/// The fixture route supplies the proxy's signed grant directly; API ticket
/// issuance and live user authorization have separate route-level coverage.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated sshd and the compiled Desktop native acceptance test"]
async fn native_desktop_tcp_streams_cross_a_real_jump_session_and_stop() {
    use crate::integrations::proxy::{
        ProxySharedSecretProvider, StaticProxySharedSecretProvider,
        ws_token::create_proxy_forward_ws_token,
    };
    use piping_contracts::ssh_forward::ForwardTarget;
    use piping_inventory_domain::config::ProxyConfig;

    async fn bridge(
        axum::extract::State(state): axum::extract::State<Arc<ProxyState>>,
        axum::extract::Path(id): axum::extract::Path<Uuid>,
        headers: axum::http::HeaderMap,
        ws: axum::extract::ws::WebSocketUpgrade,
    ) -> axum::response::Response {
        ws_forward_handler(state, id, headers, ws).await
    }

    struct ServerGuard(tokio::task::JoinHandle<()>);
    impl Drop for ServerGuard {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    let binary = std::env::var_os("PIPING_DESKTOP_FORWARD_TEST_BINARY")
        .expect("set PIPING_DESKTOP_FORWARD_TEST_BINARY to the compiled Desktop test binary");
    assert!(
        Path::new(&binary).is_file(),
        "Desktop test binary is missing"
    );
    let fixture = Fixture::load().await;
    let payload = fixture.payload(true).await;
    let provider = StaticProxySharedSecretProvider::ephemeral_embedded()
        .expect("private test proxy credential");
    let credential = provider.get().expect("private test proxy credential");
    let state = Arc::new(
        ProxyState::new_with_provider(&ProxyConfig::default(), Arc::new(provider))
            .expect("native proxy state"),
    );
    let connection_id = Uuid::now_v7();
    let metrics = Arc::new(RwLock::new(ConnectionMetricsState::default()));
    let entry = super::super::ProxyConnection::new(payload.clone(), metrics.clone());
    let generation = entry.generation;
    let session = start_ssh_session_runtime(connection_id, &payload, metrics.clone())
        .await
        .expect("native jump session");
    let _runtime_guard = RuntimeGuard(session.clone());
    wait_ready(&session).await;
    *session.generation.lock().expect("generation lock") = Some(generation);
    state.connections.write().await.insert(connection_id, entry);
    state
        .ssh_sessions
        .write()
        .await
        .insert(connection_id, session.clone());

    let target = ForwardTarget {
        host: fixture.echo_host,
        port: fixture.echo_port,
    };
    let token = create_proxy_forward_ws_token(
        &credential.secret,
        connection_id,
        Uuid::now_v7(),
        generation,
        &target,
    )
    .expect("destination-scoped internal proxy grant");
    let bind: std::net::SocketAddr = std::env::var("PIPING_FORWARD_NATIVE_BIND")
        .unwrap_or_else(|_| "127.0.0.1:0".to_string())
        .parse()
        .expect("native forwarding fixture bind address");
    assert!(
        bind.ip().is_loopback(),
        "native forwarding fixture must bind loopback"
    );
    let listener = TcpListener::bind(bind)
        .await
        .expect("native fixture WebSocket listener");
    let address = listener
        .local_addr()
        .expect("native fixture WebSocket address");
    let origin = std::env::var("PIPING_FORWARD_NATIVE_WS_ORIGIN")
        .unwrap_or_else(|_| format!("ws://{address}"));
    let mut endpoint = url::Url::parse(&origin).expect("native forwarding fixture origin");
    assert!(
        matches!(endpoint.scheme(), "ws" | "wss")
            && endpoint.username().is_empty()
            && endpoint.password().is_none()
            && endpoint.query().is_none()
            && endpoint.fragment().is_none()
            && endpoint.host_str().is_some_and(|host| host == "localhost"
                || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())),
        "native forwarding fixture origin must be local and credential-free"
    );
    endpoint.set_path(&format!("/api/v1/ws/ssh/{connection_id}/forward"));
    let router = axum::Router::new()
        .route(
            "/api/v1/ws/ssh/{session_id}/forward",
            axum::routing::get(bridge),
        )
        .with_state(state);
    let _server = ServerGuard(tokio::spawn(async move {
        axum::serve(listener, router)
            .await
            .expect("native fixture transport server");
    }));
    let mut desktop = Command::new(binary);
    desktop
        .args([
            "--ignored",
            "--exact",
            "port_forward::tests::native_backend_tcp_forward",
            "--nocapture",
        ])
        .env("PIPING_FORWARD_TEST_WS_URL", endpoint.as_str())
        .env("PIPING_FORWARD_TEST_TOKEN", &token)
        .env("PIPING_FORWARD_TEST_SESSION_ID", connection_id.to_string())
        .kill_on_drop(true);
    if let Some(certificate) = std::env::var_os("PIPING_FORWARD_NATIVE_CA_FILE") {
        desktop.env("SSL_CERT_FILE", certificate);
    }
    let output = timeout(Duration::from_secs(120), desktop.output()).await;
    if !matches!(&output, Ok(Ok(output)) if output.status.success()) {
        // Reap the PTY reader before a panic can shut down the test runtime.
        shutdown_fixture(&session).await;
    }
    let output = output
        .expect("native Desktop forwarding timeout")
        .expect("start native Desktop forwarding test");
    let diagnostics = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
    .replace(&token, "[redacted]");
    assert!(
        output.status.success(),
        "native Desktop forwarding failed: {diagnostics}"
    );
    assert!(
        diagnostics.contains("1 passed; 0 failed")
            && diagnostics.contains("native_backend_tcp_forward ... ok"),
        "the compiled Desktop binary did not execute the required native test: {diagnostics}",
    );
    let result = run_ssh_exec_runtime(
        connection_id,
        &payload,
        metrics,
        exec_request("printf PIP636_MASTER_OK"),
        SshProcessMetricsMode::Sidecar,
        session.control_path(),
    )
    .await
    .expect("SSH master remains usable after stopping its tunnel");
    assert!(result.success);
    assert_eq!(result.stdout.bytes, b"PIP636_MASTER_OK");
    shutdown_fixture(&session).await;
}
