use super::host::HostPolicy;
use crate::streams::heartbeat::HeartbeatStatus;
use crate::{Config, DEFAULT_READ_ADMISSION_SLOTS, verify_release};
use percent_encoding::percent_decode_str;
use std::net::IpAddr;

/// The release starts only at the head sqlx revision. A rollback restores the
/// complete previous release bundle, not an older pin in this binary's startup
/// list.
pub const PRODUCTION_REVISIONS: &[&str] = &["sqlx_10"];

pub fn check_revision(actual: &str, allowed: &[String]) -> Result<(), String> {
    if allowed.iter().any(|value| value == actual) {
        Ok(())
    } else {
        Err("migration revision is outside the compiled allowlist".into())
    }
}

pub fn connection_budget(
    services: u32,
    workers: u32,
    pool: u32,
    overflow: u32,
    reserve: u32,
    rust_pool: u32,
) -> Option<u32> {
    services
        .checked_mul(workers)?
        .checked_mul(pool.checked_add(overflow)?.checked_add(1)?)?
        .checked_add(reserve)?
        .checked_add(rust_pool)
}

pub fn validate_budget(total: u32, configured_max: u32, observed_max: u32) -> Result<(), String> {
    if total <= configured_max && total <= observed_max {
        Ok(())
    } else {
        Err("connection budget exceeds configured or observed max_connections".into())
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PreparedBudget {
    version: u32,
    release_sha: String,
    environment_digest: String,
    services: u32,
    workers: u32,
    pool: u32,
    overflow: u32,
    reserve: u32,
    rust_pool: u32,
    python_budget: u32,
    /// One when the dedicated cache listener connection is budgeted, else zero.
    /// Absent from artifacts that predate the listener, which read as zero.
    #[serde(default)]
    cache_listener: u32,
    #[serde(default)]
    stream_listener: u32,
    total: u32,
    configured_max_connections: u32,
}

impl PreparedBudget {
    /// Python's budget, the Rust pool and the optional listener connection.
    fn expected_total(&self) -> Option<u32> {
        self.python_budget
            .checked_add(self.rust_pool)?
            .checked_add(self.cache_listener)?
            .checked_add(self.stream_listener)
    }
}

/// Validate public budget metadata only; the prestart helper checks the secret file digest.
pub fn validate_prepared_budget(config: &Config, json: &str) -> Result<(), String> {
    let budget: PreparedBudget =
        serde_json::from_str(json).map_err(|_| "invalid prepared budget")?;
    let total = connection_budget(
        budget.services,
        budget.workers,
        budget.pool,
        budget.overflow,
        budget.reserve,
        budget.rust_pool,
    )
    .and_then(|total| total.checked_add(budget.cache_listener))
    .and_then(|total| total.checked_add(budget.stream_listener));
    if budget.version != 1
        || budget.cache_listener > 1
        || budget.stream_listener > 1
        || (budget.stream_listener == 1 && budget.workers < 4)
        || budget.release_sha != config.release_sha
        || budget.environment_digest.len() != 64
        || !budget
            .environment_digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || budget.rust_pool != config.pool_max
        || budget.python_budget != config.python_budget
        || budget.configured_max_connections != config.configured_max_connections
        || total != Some(budget.total)
        || budget.expected_total() != total
    {
        return Err("prepared budget does not match runtime configuration".into());
    }
    validate_config(config)?;
    // The listener connection is outside `pool_max`, so check the whole budget.
    validate_budget(
        budget.total,
        config.configured_max_connections,
        config.configured_max_connections,
    )
}

/// Build the runtime configuration from the flat deployed environment.
///
/// The reviewed staging unit loads `.runtime-release.env` and
/// `.runtime-rust/runtime.env` and passes the prepared budget artifact with
/// `--budget-file`; the contract harness passes one `RUST_CONFIG` document
/// instead. Both routes end at the same validated `Config`, so a deployed
/// start cannot skip a check the tests hold.
pub fn config_from_deployed_environment(
    environment: &std::collections::HashMap<String, String>,
    bind: std::net::SocketAddr,
    budget_json: &str,
) -> Result<Config, String> {
    let required = |key: &str| {
        environment
            .get(key)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| format!("{key} must be set in the deployed environment"))
    };
    let raw_required = |key: &str| {
        environment
            .get(key)
            .filter(|value| !value.trim().is_empty())
            .cloned()
            .ok_or_else(|| format!("{key} must be set in the deployed environment"))
    };
    let release_sha = required("RELEASE_SHA")?;
    let budget: PreparedBudget = serde_json::from_str(budget_json)
        .map_err(|_| "the prepared budget artifact is not valid JSON")?;
    let read_admission_slots = environment
        .get("READ_ADMISSION_SLOTS")
        .map(|value| value.trim().parse::<u32>())
        .transpose()
        .map_err(|_| "READ_ADMISSION_SLOTS must be a positive integer")?
        .unwrap_or(DEFAULT_READ_ADMISSION_SLOTS);
    let rust_pool = read_admission_slots
        .checked_add(1)
        .filter(|_| read_admission_slots >= 1)
        .ok_or("READ_ADMISSION_SLOTS must be positive and leave room for readiness")?;
    if budget.version != 1 || budget.release_sha != release_sha {
        return Err("the prepared budget artifact does not belong to this release".into());
    }
    if budget.rust_pool != rust_pool
        || budget.cache_listener > 1
        || budget.stream_listener > 1
        || (budget.stream_listener == 1 && budget.workers < 4)
        || budget.expected_total() != Some(budget.total)
    {
        return Err("the prepared budget artifact is internally inconsistent".into());
    }
    let deployment = required("ENVIRONMENT")?;
    // Refuse a malformed market setting before serving, as Python refuses it.
    let market_write = super::market_write::MarketWriteOptions::from_deployed_environment(
        environment,
        &deployment,
    )?;
    let config = Config {
        kyc_execution_gate_enabled: deployed_bool(environment, "KYC_EXECUTION_GATE_ENABLED", true)?,
        environment: deployment,
        release_sha,
        migration_revision: required("MIGRATION_REVISION")?,
        database_url: required("DATABASE_URL")?,
        db_session_time_zone: required("DB_SESSION_TIME_ZONE")?,
        prepared_budget: Some(budget_json.to_owned()),
        bind,
        read_admission_slots,
        pool_max: rust_pool,
        python_budget: budget.python_budget,
        configured_max_connections: budget.configured_max_connections,
        fleet_artifact_path: environment
            .get("FLEET_ARTIFACT_PATH")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(crate::fleet_artifact_default),
        compliance_eur_usd_rate: environment
            .get("COMPLIANCE_EUR_USD_RATE")
            .map(|value| value.trim().parse::<rust_decimal::Decimal>())
            .transpose()
            .map_err(|_| "COMPLIANCE_EUR_USD_RATE must be a decimal number")?,
        phase2: crate::Phase2Options {
            // Task 23: the deploy transaction writes these to the Rust runtime
            // file only. A deployed start without them is refused rather than
            // serving Phase 2 routes with an unverifiable token authority.
            jwt_secret: Some(raw_required("JWT_SECRET")?),
            jwt_secret_previous: environment
                .get("JWT_SECRET_PREVIOUS")
                .filter(|value| !value.trim().is_empty())
                .cloned(),
            jwt_issuer: Some(raw_required("JWT_ISSUER")?),
            jwt_audience: Some(raw_required("JWT_AUDIENCE")?),
            frontend_url: Some(raw_required("FRONTEND_URL")?),
            email_from: Some(raw_required("EMAIL_FROM")?),
            resend_api_key: Some(raw_required("RESEND_API_KEY")?),
            auth_domain_datasets: Some(
                std::fs::read_to_string(raw_required("AUTH_DOMAIN_DATASETS_FILE")?)
                    .map_err(|_| "AUTH_DOMAIN_DATASETS_FILE must be readable".to_owned())?,
            ),
            monitor_token: environment
                .get("MONITOR_TOKEN")
                .filter(|value| !value.is_empty())
                .cloned(),
            // PD5: only `.runtime-release.env` carries this key; the runtime
            // preparer never projects it from the deployed `.env`.
            watchlist_producer_activated_at: environment
                .get("WATCHLIST_PRODUCER_ACTIVATED_AT")
                .cloned(),
            // Written beside the activation instant in the same release file.
            watchlist_event_producer: environment.get("WATCHLIST_EVENT_PRODUCER").cloned(),
            system_status: environment.get("SYSTEM_STATUS").cloned(),
            system_status_message: environment.get("SYSTEM_STATUS_MESSAGE").cloned(),
            // The deploy preparer projects the environment's public API host;
            // an absent key leaves the in-app Host check off.
            allowed_hosts: environment.get("ALLOWED_HOSTS").cloned(),
            market_write,
            offboarding_enabled: deployed_bool(environment, super::offboarding::SWITCH, false)?,
            agent: deployed_agent_options(environment)?,
            desk: super::desk_config::DeskOptions::from_environment(environment)?,
        },
    };
    // Refuse an unknown status or an over-long message before serving, like
    // every other deployed setting.
    HeartbeatStatus::parse(
        config.phase2.system_status.as_deref(),
        config.phase2.system_status_message.as_deref(),
    )?;
    HostPolicy::parse(config.phase2.allowed_hosts.as_deref())?;
    Ok(config)
}

fn deployed_agent_options(
    environment: &std::collections::HashMap<String, String>,
) -> Result<super::agent_config::AgentOptions, String> {
    let defaults = super::agent_config::AgentOptions::default();
    let integer = |key: &str, default: u64| {
        environment
            .get(key)
            .map(|value| value.trim().parse::<u64>())
            .transpose()
            .map_err(|_| format!("{key} must be a positive integer"))
            .map(|value| value.unwrap_or(default))
    };
    let options = super::agent_config::AgentOptions {
        enabled: deployed_bool(environment, super::agent::SWITCH, false)?,
        voice_enabled: deployed_bool(environment, super::agent::VOICE_SWITCH, false)?,
        model: environment
            .get("AGENT_MODEL")
            .cloned()
            .unwrap_or(defaults.model),
        rate_limit_messages: u32::try_from(integer(
            "AGENT_RATE_LIMIT_MESSAGES",
            u64::from(defaults.rate_limit_messages),
        )?)
        .map_err(|_| "AGENT_RATE_LIMIT_MESSAGES is too large".to_owned())?,
        rate_limit_window_seconds: integer(
            "AGENT_RATE_LIMIT_WINDOW_SECONDS",
            defaults.rate_limit_window_seconds,
        )?,
        daily_token_budget: integer("AGENT_DAILY_TOKEN_BUDGET", defaults.daily_token_budget)?,
    };
    options.validate()?;
    Ok(options)
}

/// Resolve a deployed boolean switch. The environment file decides, so Rust
/// cannot answer differently from Python; an absent key takes the caller's
/// default, which mirrors the Python setting it stands for.
fn deployed_bool(
    environment: &std::collections::HashMap<String, String>,
    key: &str,
    default: bool,
) -> Result<bool, String> {
    match environment.get(key) {
        None => Ok(default),
        Some(value) => match value.trim().to_ascii_lowercase().as_str() {
            "true" | "t" | "y" | "yes" | "1" | "on" => Ok(true),
            "false" | "f" | "n" | "no" | "0" | "off" => Ok(false),
            _ => Err(format!("{key} must be true or false")),
        },
    }
}

/// The two arguments the reviewed staging unit passes: the loopback bind and
/// the path of the prepared budget artifact. Absolute paths only, so a start
/// from an unexpected working directory cannot redirect the read.
pub fn deployed_arguments(
    arguments: &[String],
) -> Result<(std::net::SocketAddr, std::path::PathBuf), String> {
    let (mut bind, mut budget) = (None, None);
    let mut index = 0;
    while index < arguments.len() {
        let flag = arguments[index].as_str();
        let value = arguments
            .get(index + 1)
            .ok_or_else(|| format!("{flag} requires a value"))?;
        let slot = match flag {
            "--bind" => &mut bind,
            "--budget-file" => &mut budget,
            other => return Err(format!("unsupported argument: {other}")),
        };
        if slot.is_some() {
            return Err(format!("{flag} was given more than once"));
        }
        *slot = Some(value.clone());
        index += 2;
    }
    let bind = bind
        .ok_or("--bind is required")?
        .parse()
        .map_err(|_| "--bind is not a socket address".to_owned())?;
    let budget = std::path::PathBuf::from(budget.ok_or("--budget-file is required")?);
    if !budget.is_absolute() {
        return Err("--budget-file must be an absolute path".into());
    }
    Ok((bind, budget))
}

/// The operator flag of the one-shot watchlist producer bootstrap.
pub const BOOTSTRAP_PRODUCER_FLAG: &str = "--bootstrap-watchlist-producer";

/// The arguments of the one-shot bootstrap: the flag, then the absolute path
/// of the prepared budget artifact. It binds no socket, so no `--bind`.
pub fn bootstrap_arguments(arguments: &[String]) -> Result<std::path::PathBuf, String> {
    match arguments {
        [flag, budget_flag, path]
            if flag == BOOTSTRAP_PRODUCER_FLAG && budget_flag == "--budget-file" =>
        {
            let path = std::path::PathBuf::from(path);
            if path.is_absolute() {
                Ok(path)
            } else {
                Err("--budget-file must be an absolute path".into())
            }
        }
        _ => Err(format!(
            "usage: {BOOTSTRAP_PRODUCER_FLAG} --budget-file <path>"
        )),
    }
}

pub(crate) struct DatabaseTarget {
    pub host: String,
    pub port: u16,
    pub database: String,
    pub user: String,
    pub password: String,
}

pub(crate) fn database_target(config: &Config) -> Result<DatabaseTarget, String> {
    let invalid = || "invalid or unsafe database URL".to_owned();
    let raw = &config.database_url;
    if raw.chars().any(char::is_whitespace) || raw.contains(['?', '#']) {
        return Err(invalid());
    }
    let url = url::Url::parse(raw).map_err(|_| invalid())?;
    if !matches!(url.scheme(), "postgres" | "postgresql") {
        return Err(invalid());
    }
    let decode = |value: &str| {
        percent_decode_str(value)
            .decode_utf8()
            .map(|value| value.into_owned())
            .map_err(|_| invalid())
    };
    let host = url
        .host_str()
        .ok_or_else(invalid)?
        .trim_matches(['[', ']'])
        .to_owned();
    let ip: IpAddr = host.parse().map_err(|_| invalid())?;
    let target = DatabaseTarget {
        host,
        port: url.port().unwrap_or(5432),
        database: decode(url.path().strip_prefix('/').ok_or_else(invalid)?)?,
        user: decode(url.username())?,
        password: decode(url.password().ok_or_else(invalid)?)?,
    };
    if !ip.is_loopback()
        || target.user.is_empty()
        || target.database.is_empty()
        || target.database.contains('/')
        || target.password.trim().is_empty()
        || matches!(
            target.password.trim().to_lowercase().as_str(),
            "postgres" | "change_me"
        )
    {
        return Err(invalid());
    }
    if config.environment == "staging"
        && (target.host != "127.0.0.1"
            || target.port != 5432
            || target.user != "verdaxis_app_staging"
            || target.database != "verdaxis_staging")
    {
        return Err(invalid());
    }
    if config.environment == "production"
        && (target.host != "127.0.0.1"
            || target.port != 5432
            || target.user != "verdaxis_app"
            || target.database != "verdaxis_prod")
    {
        return Err(invalid());
    }
    if config.environment == "test"
        && (!target.database.ends_with("_test")
            || !target
                .database
                .starts_with(|c: char| c.is_ascii_lowercase())
            || !target
                .database
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_'))
    {
        return Err(invalid());
    }
    Ok(target)
}

/// Resolve once at startup beneath WorkingDirectory/data. Storage errors leave
/// an unavailable optional path; invalid syntax and proven escapes are fatal.
pub fn resolve_fleet_artifact_path(
    configured: &std::path::Path,
    working_directory: &std::path::Path,
) -> Result<std::path::PathBuf, String> {
    use std::path::PathBuf;
    let invalid = || "invalid FLEET_ARTIFACT_PATH".to_owned();
    validate_fleet_path_syntax(configured)?;
    if !working_directory.is_absolute() {
        return Err(invalid());
    }
    let lexical_root = working_directory.join("data");
    let path = if configured.is_absolute() {
        configured.to_owned()
    } else {
        working_directory.join(configured)
    };
    // Check lexical confinement before observing the configured path. The one
    // trusted root is never inferred from an absolute configured filename.
    let suffix = path.strip_prefix(&lexical_root).map_err(|_| invalid())?;
    if suffix.as_os_str().is_empty() {
        return Err(invalid());
    }
    let root = std::fs::canonicalize(&lexical_root).unwrap_or(lexical_root);
    let mut directories = match super::safe_fs::open_root(&root) {
        Ok(directory) => vec![directory],
        Err(_) => return Ok(root.join(suffix)),
    };
    let mut names: Vec<std::ffi::OsString> = Vec::new();
    let mut pending: std::collections::VecDeque<_> = suffix
        .components()
        .map(|part| part.as_os_str().to_owned())
        .collect();
    let mut links = 0;
    while let Some(part) = pending.pop_front() {
        if part == "." {
            continue;
        }
        if part == ".." {
            if names.pop().is_none() {
                return Err(invalid());
            }
            directories.pop();
            continue;
        }
        let directory = directories.last().ok_or_else(invalid)?;
        let status =
            match rustix::fs::statat(directory, &part, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
                Ok(status) => status,
                Err(_) => {
                    return Ok(root.join(
                        names
                            .iter()
                            .chain(std::iter::once(&part))
                            .chain(pending.iter())
                            .collect::<PathBuf>(),
                    ));
                }
            };
        if rustix::fs::FileType::from_raw_mode(status.st_mode) == rustix::fs::FileType::Symlink {
            links += 1;
            if links > 40 {
                return Err(invalid());
            }
            let target =
                rustix::fs::readlinkat(directory, &part, Vec::new()).map_err(|_| invalid())?;
            use std::os::unix::ffi::OsStrExt;
            let target = std::path::Path::new(std::ffi::OsStr::from_bytes(target.to_bytes()));
            let target = if target.is_absolute() {
                let relative = target.strip_prefix(&root).map_err(|_| invalid())?;
                names.clear();
                directories.truncate(1);
                relative
            } else {
                target
            };
            // Expand in filesystem order: a component is checked for links before
            // a later parent step can remove it. Never lexically cancel x/.. .
            let mut next: std::collections::VecDeque<_> = target
                .components()
                .map(|part| part.as_os_str().to_owned())
                .collect();
            next.append(&mut pending);
            pending = next;
        } else {
            names.push(part.clone());
            if !pending.is_empty() {
                match rustix::fs::openat(
                    directory,
                    &part,
                    rustix::fs::OFlags::RDONLY
                        | rustix::fs::OFlags::DIRECTORY
                        | rustix::fs::OFlags::NOFOLLOW
                        | rustix::fs::OFlags::NONBLOCK
                        | rustix::fs::OFlags::CLOEXEC,
                    rustix::fs::Mode::empty(),
                ) {
                    Ok(child) => directories.push(child),
                    Err(_) => {
                        return Ok(
                            root.join(names.iter().chain(pending.iter()).collect::<PathBuf>())
                        );
                    }
                }
            }
        }
        if pending.len() > 128 {
            return Err(invalid());
        }
    }
    Ok(names.iter().fold(root, |path, part| path.join(part)))
}

fn validate_fleet_path_syntax(path: &std::path::Path) -> Result<(), String> {
    let text = path.to_str().ok_or("invalid FLEET_ARTIFACT_PATH")?;
    if text.trim().is_empty()
        || text.contains('\0')
        || text.ends_with(std::path::MAIN_SEPARATOR)
        || path
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
        || path.file_name().is_none()
        || (!path.is_absolute() && !path.starts_with("data"))
    {
        return Err("invalid FLEET_ARTIFACT_PATH".into());
    }
    Ok(())
}

/// One optional startup observation, not a readiness dependency. Full fleet
/// document semantics belong to the fleet reader; this probe checks bounded JSON.
pub async fn fleet_startup_probe(path: &std::path::Path) -> bool {
    use tokio::io::AsyncReadExt;
    const MAX_BYTES: u64 = 262_144;
    let read = async {
        let path = path.to_owned();
        let file = tokio::task::spawn_blocking(move || super::safe_fs::open_regular_file(&path))
            .await
            .ok()?
            .ok()?;
        if file.metadata().ok()?.len() > MAX_BYTES {
            return None;
        }
        let file = tokio::fs::File::from_std(file);
        let mut bytes = Vec::new();
        file.take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .await
            .ok()?;
        if bytes.len() > MAX_BYTES as usize {
            return None;
        }
        let document: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        (document.get("entries")?.is_array()
            && document.get("last_updated")?.is_string()
            && document.get("sources")?.is_array())
        .then_some(())
    };
    let available = matches!(
        tokio::time::timeout(std::time::Duration::from_secs(2), read).await,
        Ok(Some(()))
    );
    let availability = if available {
        "available"
    } else {
        "unavailable"
    };
    tracing::info!(availability, "optional fleet artifact startup probe");
    available
}

pub fn runtime_connection_total(config: &Config) -> Result<u32, String> {
    let extra = match config.prepared_budget.as_deref() {
        Some(json) => {
            let budget: PreparedBudget =
                serde_json::from_str(json).map_err(|_| "invalid prepared budget")?;
            if budget.cache_listener > 1
                || budget.stream_listener > 1
                || budget.release_sha != config.release_sha
            {
                return Err("listener budget does not match the release".into());
            }
            budget.cache_listener + budget.stream_listener
        }
        None => 0,
    };
    config
        .python_budget
        .checked_add(config.pool_max)
        .and_then(|total| total.checked_add(extra))
        .ok_or_else(|| "connection budget overflow".into())
}

pub fn validate_config(config: &Config) -> Result<(), String> {
    // Filesystem resolution belongs to startup, not repeated DB/state validation.
    validate_fleet_path_syntax(&config.fleet_artifact_path)?;
    config.phase2.agent.validate()?;
    if !matches!(
        config.environment.as_str(),
        "development" | "test" | "staging" | "production"
    ) {
        return Err("unsupported runtime environment".into());
    }
    // Require an explicit named zone, not an ambiguous offset or empty policy.
    // The connection hook also verifies PostgreSQL's effective zone.
    if config
        .db_session_time_zone
        .parse::<chrono_tz::Tz>()
        .is_err()
    {
        return Err("DB_SESSION_TIME_ZONE must be an IANA time zone".into());
    }
    verify_release(&config.release_sha)?;
    HeartbeatStatus::parse(
        config.phase2.system_status.as_deref(),
        config.phase2.system_status_message.as_deref(),
    )?;
    HostPolicy::parse(config.phase2.allowed_hosts.as_deref())?;
    if !config.bind.ip().is_loopback() {
        return Err("HTTP bind must be loopback".into());
    }
    if config.read_admission_slots == 0
        || config.read_admission_slots.checked_add(1) != Some(config.pool_max)
    {
        return Err(
            "read admission slots must be positive and pool_max must equal slots plus one".into(),
        );
    }
    if config
        .compliance_eur_usd_rate
        .is_some_and(|rate| rate <= rust_decimal::Decimal::ZERO)
    {
        return Err("COMPLIANCE_EUR_USD_RATE must be positive".into());
    }
    let allowed: Vec<String> = serde_json::from_str(include_str!(
        "../../../../deploy/rust/allowed-revisions.json"
    ))
    .map_err(|_| "invalid compiled revision allowlist")?;
    check_revision(&config.migration_revision, &allowed)?;
    if config.environment == "production" {
        if !PRODUCTION_REVISIONS.contains(&config.migration_revision.as_str()) {
            return Err("production requires its reviewed union checkpoint".into());
        }
        if config.prepared_budget.is_none() {
            return Err("production requires its prepared connection budget".into());
        }
    }
    database_target(config)?;
    let total = runtime_connection_total(config)?;
    validate_budget(
        total,
        config.configured_max_connections,
        config.configured_max_connections,
    )
}

#[cfg(test)]
mod agent_tests {
    use super::deployed_agent_options;
    use std::collections::HashMap;

    #[test]
    fn deployed_agent_switch_uses_existing_boolean_spellings() {
        assert!(!deployed_agent_options(&HashMap::new()).unwrap().enabled);
        for raw in ["true", "t", "y", "yes", "1", "on", " True "] {
            let environment = HashMap::from([("AGENT_ENABLED".to_owned(), raw.to_owned())]);
            assert!(
                deployed_agent_options(&environment).unwrap().enabled,
                "{raw}"
            );
        }
        for raw in ["false", "f", "n", "no", "0", "off", " OFF "] {
            let environment = HashMap::from([("AGENT_ENABLED".to_owned(), raw.to_owned())]);
            assert!(
                !deployed_agent_options(&environment).unwrap().enabled,
                "{raw}"
            );
        }
        for raw in ["", "enabled", "2"] {
            let environment = HashMap::from([("AGENT_ENABLED".to_owned(), raw.to_owned())]);
            assert!(deployed_agent_options(&environment).is_err(), "{raw}");
        }
    }

    #[test]
    fn deployed_voice_switch_is_off_by_default_and_uses_boolean_spellings() {
        assert!(
            !deployed_agent_options(&HashMap::new())
                .unwrap()
                .voice_enabled
        );
        for (raw, expected) in [
            ("true", true),
            (" on ", true),
            ("false", false),
            ("0", false),
        ] {
            let environment = HashMap::from([("AGENT_VOICE_ENABLED".to_owned(), raw.to_owned())]);
            let options = deployed_agent_options(&environment).unwrap();
            assert_eq!(options.voice_enabled, expected, "{raw}");
        }
        for raw in ["", "voice", "2"] {
            let environment = HashMap::from([("AGENT_VOICE_ENABLED".to_owned(), raw.to_owned())]);
            assert!(deployed_agent_options(&environment).is_err(), "{raw}");
        }
    }

    #[test]
    fn deployed_agent_limits_parse_and_validate() {
        for (key, maximum) in [
            ("AGENT_RATE_LIMIT_MESSAGES", 10_000_u64),
            ("AGENT_RATE_LIMIT_WINDOW_SECONDS", 86_400),
            ("AGENT_DAILY_TOKEN_BUDGET", 1_000_000_000),
        ] {
            for raw in ["1".to_owned(), format!(" +{maximum} ")] {
                let environment = HashMap::from([(key.to_owned(), raw.clone())]);
                assert!(deployed_agent_options(&environment).is_ok(), "{key}={raw}");
            }
            for raw in ["", "0", "-1", "1e2", "1_0", "1.5", "18446744073709551616"] {
                let environment = HashMap::from([(key.to_owned(), raw.to_owned())]);
                assert!(deployed_agent_options(&environment).is_err(), "{key}={raw}");
            }
            let environment = HashMap::from([(key.to_owned(), (maximum + 1).to_string())]);
            assert!(deployed_agent_options(&environment).is_err(), "{key}");
        }
        let environment = HashMap::from([
            ("AGENT_RATE_LIMIT_MESSAGES".to_owned(), "7".to_owned()),
            (
                "AGENT_RATE_LIMIT_WINDOW_SECONDS".to_owned(),
                "30".to_owned(),
            ),
            ("AGENT_DAILY_TOKEN_BUDGET".to_owned(), "900".to_owned()),
        ]);
        let options = deployed_agent_options(&environment).unwrap();
        assert_eq!(options.rate_limit_messages, 7);
        assert_eq!(options.rate_limit_window_seconds, 30);
        assert_eq!(options.daily_token_budget, 900);
        for model in ["", "unknown"] {
            let environment = HashMap::from([("AGENT_MODEL".to_owned(), model.to_owned())]);
            assert!(deployed_agent_options(&environment).is_err());
        }
    }
}
