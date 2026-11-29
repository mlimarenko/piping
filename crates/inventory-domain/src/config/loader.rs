use std::{env, error::Error, ffi::OsString};

use config::{Config, ConfigError, Environment, File, Map};

use super::Settings;

/// Environment source for `PIPING_*` variables.
///
/// `Vec<String>` settings (e.g. `server.cors_allowed_origins`,
/// `auth.oidc_scopes`) are populated from a comma-separated env value —
/// `PIPING_SERVER__CORS_ALLOWED_ORIGINS=https://a.example,https://b.example`.
/// The list separator is scoped to the known list keys so ordinary string
/// settings that legitimately contain commas are never split.
fn piping_env_source(
    vars: impl IntoIterator<Item = (OsString, OsString)>,
) -> Result<Environment, ConfigError> {
    let mut settings = Map::new();
    for (key, value) in vars {
        let Ok(key) = key.into_string() else { continue };
        let key = key.to_lowercase();
        let Some(setting) = key.strip_prefix("piping_") else {
            continue;
        };
        // The reporter alone reads these values, so invalid diagnostics cannot stop startup.
        if setting.starts_with("error_reporting_") {
            continue;
        }
        let value = value.into_string().map_err(|_| {
            ConfigError::Message(format!("env variable {key:?} contains non-Unicode data"))
        })?;
        settings.insert(setting.replace("__", "."), value);
    }
    Ok(Environment::default()
        .try_parsing(true)
        .list_separator(",")
        .with_list_parse_key("server.cors_allowed_origins")
        .with_list_parse_key("auth.oidc_scopes")
        .with_list_parse_key("playbook_runtime.approved_inventory_runtime_digests")
        .source(Some(settings)))
}

/// Load settings from config files and environment variables
///
/// Loads configuration in the following order (later sources override earlier):
/// 1. `config/default.toml` (base configuration)
/// 2. `config/local.toml` (optional, for local overrides)
/// 3. Environment variables with `PIPING_` prefix and `__` separator
///
/// Environment variables are converted from `PIPING_DATABASE__URL` to `database.url`,
/// `PIPING_REDIS__URL` to `redis.url`, etc.
/// Use double underscores between nesting levels so single underscores remain in keys,
/// e.g. `PIPING_AUTH__LOCAL_ENABLED` maps to `auth.local_enabled`.
pub fn load_settings() -> Result<Settings, Box<dyn Error + Send + Sync>> {
    let builder = Config::builder()
        .add_source(File::with_name("config/default").required(true))
        .add_source(File::with_name("config/local").required(false))
        .add_source(piping_env_source(env::vars_os())?);

    let config = builder.build()?;

    let settings: Settings = config.try_deserialize()?;

    Ok(settings)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::ffi::OsStringExt;

    #[derive(serde::Deserialize)]
    struct ServerOnly {
        server: CorsOnly,
    }

    #[derive(serde::Deserialize)]
    struct CorsOnly {
        cors_allowed_origins: Vec<String>,
    }

    #[derive(serde::Deserialize)]
    struct MonitoringOnly {
        monitoring: crate::config::MonitoringConfig,
    }

    #[test]
    fn list_ping_max_age_parses_from_its_documented_env_var() {
        let source = piping_env_source([(
            "PIPING_MONITORING__LIST_PING_MAX_AGE_SECONDS".into(),
            "120".into(),
        )])
        .expect("collect environment");
        let config = Config::builder()
            .add_source(source)
            .build()
            .expect("build config");
        let parsed: MonitoringOnly = config.try_deserialize().expect("deserialize");
        assert_eq!(parsed.monitoring.list_ping_max_age_seconds, Some(120));
    }

    #[test]
    fn cors_allowed_origins_parse_from_comma_separated_env() {
        let source = piping_env_source([(
            "PIPING_SERVER__CORS_ALLOWED_ORIGINS".into(),
            "https://a.example,https://b.example".into(),
        )])
        .expect("collect environment");
        let config = Config::builder()
            .add_source(source)
            .build()
            .expect("build config");
        let parsed: ServerOnly = config.try_deserialize().expect("deserialize");
        assert_eq!(
            parsed.server.cors_allowed_origins,
            vec![
                "https://a.example".to_string(),
                "https://b.example".to_string()
            ],
            "a comma-separated env value must populate the CORS origin list so \
             env-driven deployments can restrict origins"
        );
    }

    #[cfg(unix)]
    #[test]
    fn malformed_reporter_values_do_not_block_other_settings() {
        let source = piping_env_source([
            (
                "PIPING_ERROR_REPORTING_DSN".into(),
                OsString::from_vec(b"fixture-dsn\xff".to_vec()),
            ),
            (
                "PIPING_ERROR_REPORTING_ENABLED".into(),
                OsString::from_vec(b"\xff".to_vec()),
            ),
            ("PIPING_SERVER__PORT".into(), "7000".into()),
        ])
        .expect("ignore reporter values before decoding");
        let config = Config::builder().add_source(source).build().unwrap();
        assert_eq!(config.get_int("server.port").unwrap(), 7000);
    }

    #[cfg(unix)]
    #[test]
    fn malformed_setting_error_names_the_key_not_the_value() {
        let Err(error) = piping_env_source([(
            "PIPING_DATABASE__URL".into(),
            OsString::from_vec(b"fixture-secret-marker\xff".to_vec()),
        )]) else {
            panic!("accepted a malformed database setting");
        };
        let error = error.to_string();
        assert!(error.contains("piping_database__url"));
        assert!(!error.contains("fixture-secret-marker"));
    }
}
