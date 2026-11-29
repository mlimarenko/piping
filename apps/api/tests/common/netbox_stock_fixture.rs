use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use base64::Engine as _;
use serde_json::Value;
use tempfile::TempDir;
use tokio::process::Command;
use uuid::Uuid;

use super::{TestResult, require};

const PROFILE: &str = "netbox-stock-site";
const LABEL: &str = "io.piping.fixture";
const PROJECT_LABEL: &str = "io.piping.fixture.project";
const BACKEND_PORT: u16 = 7000;
const NETBOX_PORT: u16 = 8080;
const PIPING_DB: &str = "piping_netbox_stock_site";
const NETBOX_DB: &str = "netbox_stock_site";
const SERVICES: [&str; 7] = [
    "backend",
    "postgres",
    "redis",
    "netbox",
    "netbox-worker",
    "netbox-postgres",
    "netbox-redis",
];
const CLI_TIMEOUT: Duration = Duration::from_secs(30);
const COMPOSE_FILES: [(&str, &str); 3] = [
    ("compose.yaml", "compose.yaml"),
    ("compose-dev.yaml", "compose-dev.yaml"),
    (
        "tests/compose/docker-compose.netbox-stock-site.yml",
        "compose-stock-site.yaml",
    ),
];
pub(super) const CALLBACK_BASE: &str = "http://backend.stock-netbox.test:7000";
pub(super) const NETBOX_INTERNAL: &str = "http://netbox:8080";

pub(super) struct Fixture {
    root: PathBuf,
    docker_config: TempDir,
    pub(super) project: String,
    owner: String,
    image: String,
    env: BTreeMap<&'static str, String>,
    pub(super) netbox_token: String,
    pub(super) webhook_secret: String,
}

pub(super) struct Targets<'a> {
    fixture: &'a Fixture,
    postgres: String,
    pub(super) backend: SocketAddrV4,
    pub(super) netbox: SocketAddrV4,
}

fn random<const N: usize>() -> TestResult<[u8; N]> {
    let mut bytes = [0; N];
    openssl::rand::rand_bytes(&mut bytes).map_err(|_| "cannot generate fixture credentials")?;
    Ok(bytes)
}

impl Fixture {
    pub(super) async fn prepare() -> TestResult<Self> {
        require(
            env::var("NETBOX_TEST_PROFILE").as_deref() == Ok(PROFILE),
            "use make netbox-test NETBOX_TEST_PROFILE=netbox-stock-site",
        )?;
        let project = format!("piping-netbox-site-{}", Uuid::new_v4().simple());
        let owner = Uuid::new_v4().simple().to_string();
        let image = format!("{project}-backend:{owner}");
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .map_err(|_| "cannot locate the source Compose files")?;
        let docker_config = tempfile::tempdir().map_err(|_| "cannot isolate the Docker config")?;
        // Startup and teardown must use the same declarations as the ownership check.
        for (source, copy) in COMPOSE_FILES {
            fs::copy(root.join(source), docker_config.path().join(copy))
                .map_err(|_| "cannot snapshot the fixture Compose files")?;
        }
        let key = hex::encode(random::<6>()?);
        let token = hex::encode(random::<20>()?);
        let netbox_token = format!("nbt_{key}.{token}");
        let mut env = BTreeMap::from([
            ("NETBOX_STOCK_OWNER", owner.clone()),
            ("NETBOX_STOCK_PROJECT", project.clone()),
            ("POSTGRES_DB", PIPING_DB.into()),
            ("NETBOX_DB_NAME", NETBOX_DB.into()),
            ("NETBOX_SUPERUSER_API_KEY", key),
            ("NETBOX_SUPERUSER_API_TOKEN", token),
            ("API_TOKEN_PEPPER_1", hex::encode(random::<32>()?)),
            (
                "PIPING_SECRETS__CIPHER_KEY_B64",
                base64::engine::general_purpose::STANDARD.encode(random::<32>()?),
            ),
            ("PIPING_BACKEND_IMAGE", image.clone()),
            // Required for Compose interpolation, but these services are never started.
            ("PIPING_FRONTEND_IMAGE", image.clone()),
            ("PIPING_ANSIBLE_RUNNER_IMAGE", image.clone()),
            ("PIPING_DOCKER_GID", "0".into()),
            ("PIPING_ANSIBLE_STATE_ROOT", "/unused".into()),
            ("PIPING_ANSIBLE_JOB_ROOT", "/unused".into()),
            ("PIPING_TELEMETRY_ENABLED", "false".into()),
            ("OTEL_SDK_DISABLED", "true".into()),
            ("PIPING_OFFICIAL_CATALOG_REFRESH_ENABLED", "false".into()),
            ("PIPING_START_EMBEDDED_GUACD", "false".into()),
            ("PIPING_AUTH_COOKIE_SECURE", "false".into()),
        ]);
        for name in [
            "POSTGRES_PASSWORD",
            "REDIS_PASSWORD",
            "PIPING_AUTH_PASSWORD_PEPPER",
            "PIPING_AUTH_LOCAL_ADMIN_PASSWORD",
            "NETBOX_SECRET_KEY",
            "NETBOX_DB_PASSWORD",
            "NETBOX_REDIS_PASSWORD",
            "NETBOX_SUPERUSER_PASSWORD",
            "NETBOX_STOCK_METRICS_TOKEN",
        ] {
            env.insert(name, hex::encode(random::<32>()?));
        }
        let fixture = Self {
            root,
            docker_config,
            project,
            owner,
            image,
            env,
            netbox_token,
            webhook_secret: hex::encode(random::<32>()?),
        };
        fixture.check_compose_config().await?;
        fixture.check_no_resources().await?;
        require(
            fixture.image_id().await?.is_empty(),
            "fixture image tag already exists",
        )?;
        Ok(fixture)
    }

    fn docker(&self) -> Command {
        let mut command = Command::new("docker");
        // Never select an operator's Docker context, .env, proxies or URL overrides.
        command
            .env_clear()
            .env("PATH", env::var_os("PATH").unwrap_or_default())
            .args(["--host", "unix:///var/run/docker.sock", "--config"])
            .arg(self.docker_config.path())
            .current_dir(&self.root)
            .kill_on_drop(true)
            .stdin(Stdio::null());
        command
    }

    fn compose(&self) -> Command {
        let mut command = self.docker();
        command
            .envs(&self.env)
            .args(["compose", "--env-file", "/dev/null", "--project-name"])
            .arg(&self.project)
            .arg("--project-directory")
            .arg(&self.root)
            .args(["--profile", PROFILE]);
        for (_, copy) in COMPOSE_FILES {
            command.arg("-f").arg(self.docker_config.path().join(copy));
        }
        command
    }

    async fn check_compose_config(&self) -> TestResult {
        let rendered = checked(
            self.compose()
                .args(["config", "--format", "json"])
                .args(SERVICES),
            "render fixture Compose config",
            CLI_TIMEOUT,
        )
        .await?;
        let spec: Value =
            serde_json::from_str(&rendered).map_err(|_| "invalid Compose config JSON")?;
        let network = &spec["networks"]["piping"];
        require(
            spec["name"] == self.project
                && spec["networks"]
                    .as_object()
                    .is_some_and(|nets| nets.len() == 1)
                && network["name"] == self.network_name()
                && network["driver"] == "bridge"
                && network["internal"] == true
                && network["external"] != true
                && network["labels"][LABEL] == self.owner,
            "wrong project or fixture network",
        )?;
        require(
            spec["volumes"]
                .as_object()
                .is_none_or(|volumes| volumes.is_empty()),
            "fixture may not create or attach named volumes",
        )?;
        for name in SERVICES {
            let service = &spec["services"][name];
            require(
                service["labels"][LABEL] == self.owner
                    && service["profiles"]
                        .as_array()
                        .is_some_and(|profiles| profiles.iter().any(|profile| profile == PROFILE))
                    && service["ports"].as_array().is_none_or(Vec::is_empty)
                    && service["network_mode"].is_null()
                    && service["networks"]
                        .as_object()
                        .is_some_and(|nets| nets.len() == 1 && nets.contains_key("piping"))
                    && service["depends_on"]
                        .as_object()
                        .is_none_or(|deps| deps.keys().all(|dep| SERVICES.contains(&dep.as_str())))
                    && service["volumes_from"].is_null()
                    && service["volumes"].as_array().is_none_or(Vec::is_empty),
                &format!("unsafe Compose service: {name}"),
            )?;
        }
        let backend = &spec["services"]["backend"];
        let database_url = format!(
            "postgresql://piping:{}@postgres:5432/{PIPING_DB}",
            self.env["POSTGRES_PASSWORD"]
        );
        let redis_url = format!("redis://:{}@redis:6379/0", self.env["REDIS_PASSWORD"]);
        require(
            backend["image"] == self.image
                && backend["build"]["labels"][LABEL] == self.owner
                && backend["build"]["labels"][PROJECT_LABEL] == self.project
                && backend["environment"]["PIPING_DATABASE__URL"] == database_url
                && backend["environment"]["PIPING_REDIS__URL"] == redis_url
                && backend["environment"]["PIPING_SYNC_RUNTIME__CALLBACK_BASE_URL"]
                    == CALLBACK_BASE,
            "wrong fixture backend image, database or callback",
        )?;
        for name in ["netbox", "netbox-worker"] {
            let settings = &spec["services"][name]["environment"];
            require(
                settings["DB_HOST"] == "netbox-postgres"
                    && settings["DB_NAME"] == NETBOX_DB
                    && settings["REDIS_HOST"] == "netbox-redis"
                    && settings["REDIS_CACHE_HOST"] == "netbox-redis",
                "wrong NetBox fixture database or Redis address",
            )?;
        }
        Ok(())
    }

    fn network_name(&self) -> String {
        format!("{}_piping", self.project)
    }

    async fn check_no_resources(&self) -> TestResult {
        let label = format!("label=com.docker.compose.project={}", self.project);
        for (kind, name) in [
            ("container", format!("name=^/{}[-_]", self.project)),
            ("network", format!("name=^{}_", self.project)),
            ("volume", format!("name=^{}_", self.project)),
        ] {
            for filter in [&label, &name] {
                let mut command = self.docker();
                command.args([kind, "ls", "-q"]);
                if kind == "container" {
                    command.arg("--all");
                }
                let found = checked(
                    command.args(["--filter", filter]),
                    "check fixture resource ownership boundary",
                    CLI_TIMEOUT,
                )
                .await?;
                require(
                    found.is_empty(),
                    &format!("fixture project already has {kind} resources"),
                )?;
            }
        }
        Ok(())
    }

    async fn image_id(&self) -> TestResult<String> {
        checked(
            self.docker().args([
                "image",
                "ls",
                "--quiet",
                "--filter",
                &format!("reference={}", self.image),
            ]),
            "find fixture image",
            CLI_TIMEOUT,
        )
        .await
    }

    /// Inspect the fixture tag and return its image ID only when the image is
    /// owned by this run and exclusively tagged with the unique fixture tag.
    async fn verified_image_id(&self) -> TestResult<Option<String>> {
        if self.image_id().await?.is_empty() {
            return Ok(None);
        }
        let identity = checked(
            self.docker().args([
                "image",
                "inspect",
                "--format",
                r#"{{.Id}}|{{index .Config.Labels "io.piping.fixture"}}|{{index .Config.Labels "io.piping.fixture.project"}}|{{json .RepoTags}}"#,
                &self.image,
            ]),
            "check fixture image ownership",
            CLI_TIMEOUT,
        )
        .await?;
        let (id, owner) = identity
            .split_once('|')
            .ok_or("missing fixture image identity")?;
        require(
            id.strip_prefix("sha256:").is_some_and(is_docker_id)
                && owner == format!("{}|{}|[\"{}\"]", self.owner, self.project, self.image),
            "refusing to use an image not owned or exclusively tagged by this run",
        )?;
        Ok(Some(id.to_owned()))
    }

    pub(super) fn admin_password(&self) -> &str {
        &self.env["PIPING_AUTH_LOCAL_ADMIN_PASSWORD"]
    }

    pub(super) fn metrics_token(&self) -> &str {
        &self.env["NETBOX_STOCK_METRICS_TOKEN"]
    }

    pub(super) async fn start(&self) -> TestResult<Targets<'_>> {
        checked(
            self.compose().args(["build", "--quiet", "backend"]),
            "build the backend from this checkout",
            Duration::from_secs(3600),
        )
        .await?;
        let built_image = self
            .verified_image_id()
            .await?
            .ok_or("backend build did not produce the fixture image")?;
        self.check_no_resources().await?;
        checked(
            self.compose()
                .args([
                    "up",
                    "--wait",
                    "--wait-timeout",
                    "420",
                    "--no-build",
                    "--no-recreate",
                    "--pull",
                    "never",
                ])
                .args(SERVICES),
            "start stock NetBox and Piping (the stack images must be present locally)",
            Duration::from_secs(450),
        )
        .await?;
        let network = self.network_name();
        let network_info = checked(
            self.docker().args([
                "network",
                "inspect",
                "--format",
                r#"{{.Id}}|{{.Internal}}|{{index .Labels "io.piping.fixture"}}{{range $id, $_ := .Containers}}{{"\n"}}{{$id}}{{end}}"#,
                &network,
            ]),
            "inspect fixture network",
            CLI_TIMEOUT,
        )
        .await?;
        let mut lines = network_info.lines();
        let (network_id, properties) = lines
            .next()
            .and_then(|line| line.split_once('|'))
            .ok_or("missing fixture network identity")?;
        require(
            properties == format!("true|{}", self.owner),
            "network is not owned by the isolated fixture",
        )?;
        let mut peers: BTreeSet<_> = lines.collect();
        let mut endpoints = BTreeMap::new();
        let mut postgres = None;
        let mut backend = None;
        for service in SERVICES {
            let id = checked(
                self.compose().args(["ps", "--quiet", service]),
                "find fixture container",
                CLI_TIMEOUT,
            )
            .await?;
            require(
                peers.remove(id.as_str()),
                "expected one container on the fixture network",
            )?;
            let format = format!(
                r#"{{{{.Image}}}}|{{{{.State.Running}}}}|{{{{index .Config.Labels "com.docker.compose.project"}}}}|{{{{index .Config.Labels "com.docker.compose.service"}}}}|{{{{index .Config.Labels "io.piping.fixture"}}}}|{{{{len .HostConfig.PortBindings}}}}|{{{{len .NetworkSettings.Networks}}}}|{{{{with index .NetworkSettings.Networks "{network}"}}}}{{{{.NetworkID}}}}|{{{{.IPAddress}}}}{{{{end}}}}"#,
            );
            let inspected = checked(
                self.docker()
                    .args(["container", "inspect", "--format", &format, &id]),
                "inspect fixture container identity and address",
                CLI_TIMEOUT,
            )
            .await?;
            let (running_image, identity) = inspected
                .split_once('|')
                .ok_or("missing fixture container image identity")?;
            if service == "backend" {
                require(
                    running_image == built_image.as_str(),
                    "fixture backend container does not run the image built for this project",
                )?;
                backend = Some(id.clone());
            }
            let prefix = format!(
                "true|{}|{service}|{}|0|1|{network_id}|",
                self.project, self.owner
            );
            let ip: Ipv4Addr = identity
                .strip_prefix(&prefix)
                .and_then(|value| value.parse().ok())
                .ok_or("container does not belong exclusively to the fixture network")?;
            require(ip.is_private(), "fixture must use a private IPv4 bridge")?;
            endpoints.insert(service, ip);
            if service == "postgres" {
                postgres = Some(id);
            }
        }
        require(
            peers.is_empty(),
            "unexpected container on the fixture network",
        )?;
        let backend = backend.ok_or("missing fixture backend container")?;
        eprintln!(
            "NetBox stock Site fixture project {} backend container {} uses verified image {}",
            self.project, backend, built_image
        );
        let targets = Targets {
            fixture: self,
            postgres: postgres.ok_or("missing fixture PostgreSQL container")?,
            backend: SocketAddrV4::new(endpoints["backend"], BACKEND_PORT),
            netbox: SocketAddrV4::new(endpoints["netbox"], NETBOX_PORT),
        };
        require(
            targets
                .read_postgres(
                    "SELECT current_database() || ':' || current_setting('transaction_read_only')",
                )
                .await?
                == format!("{PIPING_DB}:on"),
            "wrong or writable observation database",
        )?;
        Ok(targets)
    }

    pub(super) async fn cleanup(&self) -> TestResult {
        // Do not use Compose down: project names alone do not prove ownership.
        let containers = self.owned_ids("container").await?;
        if !containers.is_empty() {
            checked(
                self.docker()
                    .args(["container", "rm", "--force", "--volumes"])
                    .args(containers),
                "remove this run's containers and their anonymous volumes",
                Duration::from_secs(90),
            )
            .await?;
        }
        let networks = self.owned_ids("network").await?;
        if !networks.is_empty() {
            checked(
                self.docker().args(["network", "rm"]).args(networks),
                "remove this run's network",
                CLI_TIMEOUT,
            )
            .await?;
        }
        if let Some(id) = self.verified_image_id().await? {
            checked(
                self.docker().args(["image", "rm", "--no-prune", &id]),
                "remove this run's verified backend image",
                CLI_TIMEOUT,
            )
            .await?;
            require(
                self.image_id().await?.is_empty(),
                "fixture image tag remains",
            )?;
        }
        self.check_no_resources().await
    }

    async fn owned_ids(&self, kind: &str) -> TestResult<Vec<String>> {
        let is_container = kind == "container";
        let mut list = self.docker();
        list.args([
            kind,
            "ls",
            "--quiet",
            "--no-trunc",
            "--filter",
            &format!("label={LABEL}={}", self.owner),
        ]);
        if is_container {
            list.arg("--all");
        }
        let found = checked(&mut list, "find resources created by this run", CLI_TIMEOUT).await?;
        let labels = if is_container {
            ".Config.Labels"
        } else {
            ".Labels"
        };
        let format = format!(
            r#"{{{{index {labels} "{LABEL}"}}}}|{{{{index {labels} "com.docker.compose.project"}}}}"#,
        );
        let mut ids = Vec::new();
        for id in found.lines() {
            require(is_docker_id(id), "invalid owned Docker resource ID")?;
            let identity = checked(
                self.docker()
                    .args([kind, "inspect", "--format", &format, id]),
                "verify resource ownership for cleanup",
                CLI_TIMEOUT,
            )
            .await?;
            require(
                identity == format!("{}|{}", self.owner, self.project),
                "refusing to remove a foreign Docker resource",
            )?;
            ids.push(id.to_owned());
        }
        Ok(ids)
    }
}

fn is_docker_id(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

impl Targets<'_> {
    async fn read_postgres(&self, sql: &str) -> TestResult<String> {
        checked(
            self.fixture.docker().args([
                "exec",
                "--env",
                "PGOPTIONS=-c default_transaction_read_only=on -c statement_timeout=5000",
                &self.postgres,
                "psql",
                "-XAtw",
                "--set=ON_ERROR_STOP=1",
                "--host=/var/run/postgresql",
                "--username=piping",
                "--dbname",
                PIPING_DB,
                "--command",
                sql,
            ]),
            "read fixture PostgreSQL",
            CLI_TIMEOUT,
        )
        .await
    }

    pub(super) async fn read_json(&self, sql: &str) -> TestResult<Value> {
        let output = self.read_postgres(sql).await?;
        if output.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&output).map_err(|_| "invalid PostgreSQL observation JSON".into())
    }
}

async fn checked(command: &mut Command, step: &str, deadline: Duration) -> TestResult<String> {
    let output = tokio::time::timeout(deadline, command.output())
        .await
        .map_err(|_| format!("{step}: timed out"))?
        .map_err(|error| format!("{step}: {}", error.kind()))?;
    // Compose error output can contain rendered environment values.
    require(
        output.status.success(),
        &format!("{step}: {}", output.status),
    )?;
    let stdout = String::from_utf8(output.stdout).map_err(|_| format!("{step}: invalid UTF-8"))?;
    Ok(stdout.trim().to_owned())
}
