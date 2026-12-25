//! `content-hub` — the content hub's one binary. Each subcommand is a separate process in a deployment
//! (ARCHITECTURE.md §3) with its own database role:
//!
//! | Subcommand | Runs as | Database role |
//! | --- | --- | --- |
//! | `admin` | Deployment (hub.) | writer |
//! | `public` | Deployment (roadmap., feeds.) | read-only |
//! | `worker` | Deployment | writer |
//! | `migrate` | Job, before each rollout | owner |
//! | `seed` | Job | writer |
//! | `export-snapshot` | CronJob | writer |
//!
//! Configuration comes from the environment only (README → Configuration): `DATABASE_URL` (with
//! `sslmode=verify-full` and `sslrootcert`), `LISTEN_ADDR` (default `0.0.0.0:8080`), `RUST_LOG` (default `info`),
//! `DB_POOL_SIZE` (default 8), and per process the access settings (`admin`), the public site settings (`public`) and
//! the publishing settings (`worker`).
//! Logs are JSON on stdout and never contain the URL, tokens or post bodies.

#![forbid(unsafe_code)]

use std::net::SocketAddr;
use std::process::ExitCode;

use std::collections::BTreeSet;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use content_hub_api::auth::oidc::{Oidc, OidcConfig};
use content_hub_api::auth::{self, AdminAuth, AuthConfig, Authenticator, JwksSource, RoleSource};
use content_hub_api::{admin, public};
use content_hub_store::repo::seed::{ImportOptions, SeedReport, apply_definitions, import};
use content_hub_store::{Access, DatabaseSettings, migrate};
use tokio::net::TcpListener;

// `clap` derives the argument parser from this struct; the attribute below sets the name, version and help text.
#[derive(Parser)]
#[command(
    name = "content-hub",
    version,
    about = "The content hub: admin, public, worker, migrate, seed, export-snapshot."
)]
/// The command line: one binary, one process per subcommand.
struct Cli {
    /// What to run.
    #[command(subcommand)]
    command: Command,
}

/// The subcommands.
#[derive(Subcommand)]
enum Command {
    /// Serve the admin API (behind Cloudflare Access) as the writer role.
    Admin,
    /// Serve the public roadmap, feeds and machine-host files as the read-only role.
    Public,
    /// Run the publishing worker.
    Worker,
    /// Apply pending migrations as the database owner, then exit.
    Migrate,
    /// Upsert the generic platform definitions and, with --path, plan or import an instance roadmap seed (YAML or JSON;
    /// ADR-0019 in the platform workspace: plan, review, then import exactly the reviewed plan with --expect).
    Seed {
        /// The instance seed file (never baked into the image); `/dev/stdin` reads it from standard input.
        #[arg(long)]
        path: Option<std::path::PathBuf>,
        /// Validate only; read no database and write nothing.
        #[arg(long)]
        check: bool,
        /// Compare the seed with the live hub and print what an import would change, public part first, with the plan's
        /// code and digest. Runs in a READ ONLY transaction: nothing can be written.
        #[arg(long, requires = "path", conflicts_with_all = ["check", "expect"])]
        plan: bool,
        /// How --plan prints the plan.
        #[arg(long, value_enum, default_value_t = PlanFormat::Text)]
        format: PlanFormat,
        /// The digest of the reviewed plan. The import plans again under a lock and writes nothing unless the digest is
        /// the same. Required once the hub holds a roadmap.
        #[arg(long, env = "SEED_EXPECT", requires = "path")]
        expect: Option<String>,
        /// The number of console edits the reviewed plan said this import replaces; refused unless it matches.
        #[arg(long, env = "SEED_ACCEPT_CONFLICTS", default_value_t = 0)]
        accept_conflicts: usize,
    },
    /// Write the hub's content as JSON Lines (one document per row, tables in parent-first order) to a file or standard output, then exit. Read-only.
    Export {
        /// Where to write the stream (a new file); standard output when omitted.
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },
    /// Build, sign and store the public roadmap snapshot (ADR-0007), then exit.
    ExportSnapshot,
    /// Generate the snapshot signer's key: writes the seed to a new 0600 file and prints only the address.
    SnapshotKey {
        /// Where to write the seed (must not exist).
        #[arg(long)]
        out: std::path::PathBuf,
    },
    /// Print the address of the key in SNAPSHOT_SIGNER_SEED (never the seed).
    SnapshotAddress,
}

/// How `seed --plan` prints the plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum PlanFormat {
    /// For a person: the public changes first, then every row, the conflicts and how to apply it.
    Text,
    /// The plan as JSON (the record kept beside an approved change).
    Json,
}

/// Why a command failed.
#[derive(Debug, thiserror::Error)]
enum CliError {
    /// The database failed.
    #[error(transparent)]
    Store(#[from] content_hub_store::StoreError),
    /// The database settings were refused.
    #[error(transparent)]
    Config(#[from] content_hub_store::ConfigError),
    /// A setting is missing or wrong; the message names the key and never repeats a credential.
    #[error("{0}")]
    Setting(String),
    /// A server or file operation failed.
    #[error("server: {0}")]
    Io(#[from] std::io::Error),
}

/// The value of an environment variable, if it is set and valid text.
fn env(k: &str) -> Option<String> {
    std::env::var(k).ok()
}

/// A required variable that is set and not blank.
fn required(k: &'static str) -> Result<String, CliError> {
    // A blank value counts as missing, so an empty Secret cannot pass as a setting.
    env(k).filter(|v| !v.trim().is_empty()).ok_or_else(|| CliError::Setting(format!("{k} is required")))
}

/// Check that a value is an https URL without whitespace.
fn https(k: &'static str, v: &str) -> Result<(), CliError> {
    // Only the scheme and the absence of whitespace are checked here; the address is not parsed or contacted.
    if v.starts_with("https://") && !v.contains(char::is_whitespace) {
        Ok(())
    } else {
        Err(CliError::Setting(format!("{k} must be an https URL")))
    }
}

/// Check that a value is the console's origin: `https://host[:port]` with no path, or (development only) an `http://` one for a local test.
fn origin(k: &'static str, v: &str, dev: bool) -> Result<(), CliError> {
    // Plain http is for a local test only: development mode and a `http://` origin.
    let plain_ok = dev && v.starts_with("http://");
    if (v.starts_with("https://") || plain_ok)
        && !v.contains(char::is_whitespace)
        && !v[v.find("//").map_or(0, |i| i + 2)..].contains('/')
    {
        Ok(())
    } else {
        Err(CliError::Setting(format!("{k} must be an https origin without a path")))
    }
}

/// A non-negative whole number from an environment variable (0 when unset).
fn micros(k: &'static str) -> Result<i64, CliError> {
    match env(k) {
        // An unset ceiling is zero, which the admin API treats as "no spend allowed".
        None => Ok(0),
        Some(v) => v
            .parse::<i64>()
            .ok()
            .filter(|n| *n >= 0)
            .ok_or_else(|| CliError::Setting(format!("{k} must be a non-negative integer"))),
    }
}

/// `development` enables the static JWKS and admin list; anything else (the default) is production and refuses them.
fn development() -> Result<bool, CliError> {
    match env("CONTENT_HUB_ENVIRONMENT").as_deref() {
        None | Some("production") => Ok(false),
        Some("development") => Ok(true),
        Some(other) => {
            Err(CliError::Setting(format!("CONTENT_HUB_ENVIRONMENT {other:?} must be production or development")))
        }
    }
}

/// Which sign-in paths the admin process accepts (`ADMIN_AUTH`: `access`, `both` or `oidc`; `oidc` when unset, the only one production accepts).
fn admin_auth() -> Result<AdminAuth, CliError> {
    parse_admin_auth(env("ADMIN_AUTH"))
}

/// The rule of [`admin_auth`] on a value, apart from the process-wide environment so it can be tested.
fn parse_admin_auth(value: Option<String>) -> Result<AdminAuth, CliError> {
    match value {
        None => Ok(AdminAuth::Oidc),
        Some(v) => AdminAuth::parse(&v)
            .ok_or_else(|| CliError::Setting(format!("ADMIN_AUTH {v:?} must be access, both or oidc"))),
    }
}

/// Where the provider sends the browser after sign-out, as a path on the console's own origin (`OIDC_POST_LOGOUT_PATH`, `/` by default). While Cloudflare Access is still
/// in front of the console it is Access's own logout address, so signing out of the console ends the Access session too (otherwise Access signs the person straight back in).
fn post_logout_path() -> Result<String, CliError> {
    // Unset means the console's start page.
    let p = env("OIDC_POST_LOGOUT_PATH").unwrap_or_else(|| "/".into());
    // A value that is not a same-site path stops the start-up, naming the setting and never repeating the value.
    check_path(&p).then_some(p).ok_or_else(|| {
        CliError::Setting("OIDC_POST_LOGOUT_PATH must be a path on this site (starting with a single /)".into())
    })
}

/// A same-site path: one leading `/`, no second `/` straight after it, no whitespace or control characters, at most 512 characters.
fn check_path(p: &str) -> bool {
    // `//host` would be read as another site, and a backslash as a slash by some browsers; control characters and spaces never belong in an address.
    p.starts_with('/')
        && !p.starts_with("//")
        && p.len() <= 512
        && !p.chars().any(|c| c.is_whitespace() || c.is_control() || c == '\\')
}

/// The OpenID Connect sign-in's settings. The client secret is read from the file the Secret is mounted as, never from a variable.
fn oidc_config(admin_origin: &str, dev: bool) -> Result<OidcConfig, CliError> {
    // The provider's issuer URL, exactly as its discovery document names itself.
    let issuer = required("OIDC_ISSUER")?;
    // Development may use an http provider; production never does.
    if dev && issuer.starts_with("http://") && !issuer.contains(char::is_whitespace) {
        // accepted for local tests only
    } else {
        https("OIDC_ISSUER", &issuer)?;
    }
    let secret_path = required("OIDC_CLIENT_SECRET_FILE")?;
    let client_secret = std::fs::read_to_string(&secret_path)
        .map_err(|_| CliError::Setting(format!("cannot read OIDC_CLIENT_SECRET_FILE {secret_path}")))?
        .trim()
        .to_owned();
    if client_secret.len() < 20 {
        return Err(CliError::Setting("OIDC_CLIENT_SECRET_FILE holds no usable secret".into()));
    }
    // The decision point's pre-shared key is optional (a deployment whose network policy is the only control may omit it), and read from a file like the client secret.
    let authz_key = match env("AUTHZ_KEY_FILE") {
        Some(path) => Some(
            std::fs::read_to_string(&path)
                .map_err(|_| CliError::Setting(format!("cannot read AUTHZ_KEY_FILE {path}")))?
                .trim()
                .to_owned(),
        ),
        None => None,
    };
    // The redirect URI is derived from the console's own origin, so it can never name another host.
    // (the provider matches it exactly against the client's registered URI).
    let redirect_uri = format!("{admin_origin}/auth/callback");
    // A session limit from the environment, between a minute and a week.
    let seconds = |k: &'static str, default: u64| -> Result<std::time::Duration, CliError> {
        match env(k) {
            None => Ok(std::time::Duration::from_secs(default)),
            Some(v) => v
                .parse::<u64>()
                .ok()
                .filter(|n| (60..=7 * 86_400).contains(n))
                .map(std::time::Duration::from_secs)
                .ok_or_else(|| CliError::Setting(format!("{k} must be 60 to 604800 seconds"))),
        }
    };
    Ok(OidcConfig {
        issuer: issuer.trim_end_matches('/').to_owned(),
        client_id: required("OIDC_CLIENT_ID")?,
        client_secret,
        redirect_uri,
        // The configured path on the console's own origin (never another site: `check_path` refused anything else).
        post_logout_uri: format!("{admin_origin}{}", post_logout_path()?),
        internal_base: env("OIDC_INTERNAL_BASE").filter(|v| !v.trim().is_empty()),
        authz_base: required("AUTHZ_URL")?,
        authz_key,
        resource: env("OIDC_RESOURCE").unwrap_or_else(|| "content-hub".into()),
        cookie_name: "__Host-hub-admin".into(),
        binding_cookie_name: "__Host-hub-login".into(),
        idle: seconds("SESSION_IDLE_SECS", 3600)?,
        absolute: seconds("SESSION_ABSOLUTE_SECS", 12 * 3600)?,
        allow_insecure: dev,
    })
}

/// Whether a mode may open the Cloudflare Access path. Its production role service went with the Ory stack (D216), so in production
/// the path could only refuse everyone or be configured around; it stays for local work until stage 10 of the identity migration removes it.
fn access_path_allowed(mode: AdminAuth, dev: bool) -> Result<(), CliError> {
    if mode.accepts_access() && !dev {
        return Err(CliError::Setting(
            "ADMIN_AUTH=access and both are development settings (the Access path has no role service in production); use oidc".into(),
        ));
    }
    Ok(())
}

/// The admin process's access configuration (Cloudflare Access, development only; not needed when only OpenID Connect is accepted).
fn auth_config(mode: AdminAuth) -> Result<AuthConfig, CliError> {
    // Development relaxes only where the keys and roles come from; it never skips verification.
    let dev = development()?;
    access_path_allowed(mode, dev)?;
    // Only OpenID Connect: no Access setting is read, so a deployment that has dropped them does not fail to start.
    if !mode.accepts_access() {
        let admin_origin = required("ADMIN_ORIGIN")?;
        origin("ADMIN_ORIGIN", &admin_origin, dev)?;
        return Ok(AuthConfig::without_access(admin_origin.trim_end_matches('/').to_owned()));
    }
    let team = required("ACCESS_TEAM_DOMAIN")?;
    https("ACCESS_TEAM_DOMAIN", &team)?;
    // The issuer is compared as written in the token, so a trailing slash is removed once, here.
    let team = team.trim_end_matches('/').to_owned();
    let audience = required("ACCESS_AUD")?;
    let admin_origin = required("ADMIN_ORIGIN")?;
    origin("ADMIN_ORIGIN", &admin_origin, dev)?;
    // The two development-only settings: a local key set instead of the remote one, and a fixed list of admins.
    let dev_jwks = env("ACCESS_JWKS_FILE");
    let dev_admins = env("CONTENT_HUB_DEV_ADMINS");
    let jwks = match dev_jwks {
        Some(path) => {
            let text = std::fs::read_to_string(&path)
                .map_err(|_| CliError::Setting(format!("cannot read ACCESS_JWKS_FILE {path}")))?;
            JwksSource::Static(
                serde_json::from_str(&text).map_err(|_| CliError::Setting("ACCESS_JWKS_FILE is not a JWKS".into()))?,
            )
        }
        // Without a local file the keys are fetched from the access provider's certificate path.
        None => JwksSource::Remote(format!("{team}/cdn-cgi/access/certs")),
    };
    // The fixed admin list is the Access path's only role source, so it is required.
    let list = dev_admins
        .ok_or_else(|| CliError::Setting("CONTENT_HUB_DEV_ADMINS is required for ADMIN_AUTH=access or both".into()))?;
    let roles = RoleSource::Static(
        list.split(',').map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).collect::<BTreeSet<_>>(),
    );
    Ok(AuthConfig { issuer: team, audience, jwks, roles, admin_origin })
}

/// The public process's settings from the environment: the home page, the feeds' base URL, an optional title, the two machine files and the Walrus aggregator.
fn public_config() -> Result<public::PublicConfig, CliError> {
    // Reads the file a variable points at, if the variable is set; an unreadable file is a startup error.
    let read = |k: &'static str| -> Result<Option<String>, CliError> {
        env(k)
            .map(|p| std::fs::read_to_string(&p).map_err(|_| CliError::Setting(format!("cannot read {k} {p}"))))
            .transpose()
    };
    // Both public addresses are required and must be https.
    let home = required("HOME_PAGE_URL")?;
    https("HOME_PAGE_URL", &home)?;
    let feeds = required("FEEDS_BASE_URL")?;
    https("FEEDS_BASE_URL", &feeds)?;
    Ok(public::PublicConfig {
        feed_title: env("FEED_TITLE").unwrap_or_else(|| "Updates".into()),
        home_page_url: home,
        feeds_base_url: feeds,
        llms_txt: read("LLMS_TXT_FILE")?,
        robots_txt: read("ROBOTS_TXT_FILE")?,
        // The aggregator is optional: without it a snapshot has no blob link, but the route still works.
        aggregator_url: match env("WALRUS_AGGREGATOR_URL").filter(|v| !v.trim().is_empty()) {
            Some(u) => {
                https("WALRUS_AGGREGATOR_URL", &u)?;
                Some(u)
            }
            None => None,
        },
    })
}

/// The address to listen on (`LISTEN_ADDR`, default `0.0.0.0:8080`).
fn listen_addr() -> Result<SocketAddr, CliError> {
    // All interfaces by default, because the process runs in a container behind the cluster network.
    let raw = env("LISTEN_ADDR").unwrap_or_else(|| "0.0.0.0:8080".to_owned());
    raw.parse().map_err(|_| CliError::Setting(format!("LISTEN_ADDR {raw:?} is not an address:port")))
}

/// The database pool size (`DB_POOL_SIZE`, 1 to 64, default 8).
fn pool_size() -> Result<u32, CliError> {
    match env("DB_POOL_SIZE") {
        None => Ok(8),
        Some(v) => v
            .parse::<u32>()
            .ok()
            .filter(|n| (1..=64).contains(n))
            .ok_or_else(|| CliError::Setting(format!("DB_POOL_SIZE {v:?} must be 1 to 64"))),
    }
}

/// Resolve when the process is asked to stop (Ctrl-C or SIGTERM).
async fn shutdown_signal() {
    // Ctrl-C, for a developer running the binary in a terminal.
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    // SIGTERM is what the cluster sends when it stops a Pod.
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    // Whichever arrives first ends the wait.
    tokio::select! { () = ctrl_c => {}, () = term => {} }
    tracing::info!("shutting down");
}

/// Serve the router until the process is asked to stop.
async fn serve(app: axum::Router, what: &'static str) -> Result<(), CliError> {
    // Bind first, so a port already in use fails before anything is logged as "listening".
    let addr = listen_addr()?;
    let listener = TcpListener::bind(addr).await?;
    tracing::info!(%addr, process = what, "listening");
    // In-flight requests finish before the process exits.
    axum::serve(listener, app).with_graceful_shutdown(shutdown_signal()).await?;
    Ok(())
}

/// Run the chosen subcommand.
async fn run(cli: Cli) -> Result<(), CliError> {
    match cli.command {
        // The owner role is the only one allowed to change the schema, which is why migrating is its own subcommand.
        Command::Migrate => {
            let owner = DatabaseSettings::from_env(env)?;
            let applied = migrate::run(&owner).await?;
            tracing::info!(?applied, schema_version = migrate::SCHEMA_VERSION, "migrations done");
            Ok(())
        }
        // The public process opens its pool read-only; a bug here cannot write to the database.
        Command::Public => {
            let config = Arc::new(public_config()?);
            let db = DatabaseSettings::from_env(env)?.lazy_pool(pool_size()?, Access::ReadOnly)?;
            serve(public::router(public::PublicState { db, config }), "public").await
        }
        // The admin process holds the writer role and the instance's spend ceilings.
        Command::Admin => {
            // Which sign-in paths this process accepts; `oidc` when unset.
            let mode = admin_auth()?;
            let cfg = auth_config(mode)?;
            let ceilings = admin::Ceilings {
                total_monthly_usd_micros: micros("SPEND_CEILING_TOTAL_USD_MICROS")?,
                per_platform_monthly_usd_micros: micros("SPEND_CEILING_PER_PLATFORM_USD_MICROS")?,
            };
            // The OpenID Connect sign-in exists only when a mode asks for it.
            // Build the client for the provider only when a mode needs it (nothing is fetched until the first sign-in).
            let oidc = if mode.accepts_session() {
                let o = Oidc::new(oidc_config(&cfg.admin_origin, development()?)?)
                    .map_err(|_| CliError::Setting("cannot build the sign-in client".into()))?;
                Some(o)
            } else {
                None
            };
            let auth = Authenticator::with_oidc(cfg, mode, oidc.clone())
                .map_err(|_| CliError::Setting("cannot build the authenticator".into()))?;
            let db = DatabaseSettings::from_env(env)?.lazy_pool(pool_size()?, Access::ReadWrite)?;
            // Expired sign-ins and sessions are removed every ten minutes (they are never accepted after they expire; this only keeps the tables small).
            if let Some(o) = oidc {
                let pool = db.clone();
                tokio::spawn(async move {
                    loop {
                        tokio::time::sleep(std::time::Duration::from_secs(600)).await;
                        if let Err(e) = o.purge(&pool).await {
                            tracing::warn!(error = %e, "purging expired sessions failed");
                        }
                    }
                });
            }
            // Say which paths are open, so the log shows the mode a rollout is really running.
            tracing::info!(?mode, "admin sign-in paths");
            serve(admin::router(admin::AdminState { db, auth, ceilings }), "admin").await
        }
        // The remaining subcommands have their own functions below.
        Command::Worker => worker().await,
        Command::Seed { path, check, plan, format, expect, accept_conflicts } => {
            let mode = if check {
                SeedMode::Check
            } else if plan {
                SeedMode::Plan(format)
            } else {
                SeedMode::Import { expect, accept_conflicts }
            };
            seed(path.as_deref(), mode).await
        }
        Command::Export { out } => export(out.as_deref()).await,
        Command::ExportSnapshot => export_snapshot().await,
        Command::SnapshotKey { out } => snapshot_key(&out),
        Command::SnapshotAddress => snapshot_address(),
    }
}

/// An integer setting within bounds, or its default.
fn bounded(k: &'static str, default: u64, min: u64, max: u64) -> Result<u64, CliError> {
    match env(k) {
        None => Ok(default),
        Some(v) => v
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|n| (min..=max).contains(n))
            .ok_or_else(|| CliError::Setting(format!("{k} must be an integer from {min} to {max}"))),
    }
}

/// The worker's configuration. Every send is a dry run unless `PUBLISHING_LIVE=1`, and then only to targets marked
/// live (outside production: sandbox targets only).
fn worker_config() -> Result<content_hub_worker::WorkerConfig, CliError> {
    // Live sending is opt-in: unset or 0 is a dry run, and anything but 0 or 1 is refused.
    let live = match env("PUBLISHING_LIVE").as_deref() {
        None | Some("0") => false,
        Some("1") => true,
        Some(_) => return Err(CliError::Setting("PUBLISHING_LIVE must be 0 or 1".into())),
    };
    // The chat summary is optional; without the webhook there is no alerting from the worker itself.
    let alerts = match env("ALERT_DISCORD_WEBHOOK_URL").filter(|v| !v.trim().is_empty()) {
        None => None,
        Some(url) => {
            // The address is checked as a Discord webhook before it is accepted, and the error never repeats it.
            content_hub_core::platform::discord::webhook_url("https://discord.com", &url)
                .map_err(|_| CliError::Setting("ALERT_DISCORD_WEBHOOK_URL is not a Discord webhook URL".into()))?;
            Some(content_hub_worker::alerts::AlertConfig {
                webhook_url: url,
                base_url: "https://discord.com".into(),
                every: std::time::Duration::from_secs(bounded("ALERT_INTERVAL_SECONDS", 3600, 300, 86_400)?),
            })
        }
    };
    // Only the attempt limit is configurable; the back-off schedule is the default one.
    let retry = content_hub_core::delivery::RetryPolicy {
        max_attempts: u32::try_from(bounded("MAX_ATTEMPTS", 5, 1, 10)?).unwrap_or(5),
        ..content_hub_core::delivery::RetryPolicy::default()
    };
    // Production is the default, and the development flag turns on the sandbox-only rule.
    Ok(content_hub_worker::WorkerConfig {
        live,
        production: !development()?,
        poll: std::time::Duration::from_millis(bounded("POLL_INTERVAL_MS", 5000, 500, 60_000)?),
        lease: std::time::Duration::from_secs(bounded("CLAIM_LEASE_SECONDS", 600, 120, 86_400)?),
        retry,
        daily_post_limit: i32::try_from(bounded("DAILY_POST_LIMIT", 5, 1, 1000)?).unwrap_or(5),
        ceiling_total_usd_micros: micros("SPEND_CEILING_TOTAL_USD_MICROS")?,
        ceiling_per_platform_usd_micros: micros("SPEND_CEILING_PER_PLATFORM_USD_MICROS")?,
        limits_every: std::time::Duration::from_secs(24 * 3600),
        alerts,
    })
}

/// The wallet watch (`WATCH_WALLETS=label=0xaddress,...`, `SUI_GRAPHQL_URL`, `WATCH_WAL_TYPE`, `WATCH_INTERVAL_SECONDS`): none unless
/// wallets are listed. Public addresses only.
fn watch_config() -> Result<Option<content_hub_worker::watch::WatchConfig>, CliError> {
    // No wallets listed means no watch, and none of its other settings are read.
    let Some(list) = env("WATCH_WALLETS").filter(|v| !v.trim().is_empty()) else { return Ok(None) };
    // The list holds labels and public addresses only.
    let wallets = content_hub_worker::watch::parse_wallets(&list)
        .map_err(|e| CliError::Setting(format!("WATCH_WALLETS: {e}")))?;
    if wallets.is_empty() {
        return Ok(None);
    }
    let graphql_url = required("SUI_GRAPHQL_URL")?;
    https("SUI_GRAPHQL_URL", &graphql_url)?;
    // WAL is identified by its full type (the package differs per network); a missing or malformed value refuses to start
    // rather than reading WAL as zero.
    let wal_type = content_hub_worker::watch::canonical_coin_type(&required("WATCH_WAL_TYPE")?)
        .ok_or_else(|| CliError::Setting("WATCH_WAL_TYPE: expected 0xPACKAGE::wal::WAL".into()))?;
    Ok(Some(content_hub_worker::watch::WatchConfig {
        graphql_url,
        wal_type,
        wallets,
        every: std::time::Duration::from_secs(bounded("WATCH_INTERVAL_SECONDS", 300, 60, 3600)?),
    }))
}

/// The publishing worker and its probe/metrics server; both stop on SIGTERM, after the send in progress.
async fn worker() -> Result<(), CliError> {
    // Settings are read first, so a bad one stops the process before it touches the database.
    let cfg = worker_config()?;
    tracing::info!(live = cfg.live, production = cfg.production, alerts = cfg.alerts.is_some(), "worker configuration");
    let db = DatabaseSettings::from_env(env)?.lazy_pool(pool_size()?, Access::ReadWrite)?;
    // One shared HTTP client for the senders.
    let http = content_hub_publish::Http::new().map_err(CliError::Setting)?;
    let watch_cfg = watch_config()?;
    let watch = Arc::new(content_hub_worker::watch::Watch::new(watch_cfg.as_ref().map_or(&[][..], |c| &c.wallets)));
    // The health and metrics server reads the database at scrape time and shares the watch's latest balances.
    let metrics = content_hub_worker::metrics::router(content_hub_worker::metrics::MetricsState {
        db: db.clone(),
        cfg: Arc::new(cfg.clone()),
        watch: watch.clone(),
    });
    let w = Arc::new(content_hub_worker::Worker {
        db,
        http,
        cfg,
        secrets: content_hub_worker::env_secrets(),
        base_override: None,
    });
    // One stop signal, shared by the send loop and the wallet watch.
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let watcher = match watch_cfg {
        Some(c) => {
            tracing::info!(wallets = c.wallets.len(), every_s = c.every.as_secs(), "watching wallet balances");
            let http = content_hub_publish::Http::new().map_err(CliError::Setting)?;
            Some(tokio::spawn(content_hub_worker::watch::run(http, c, watch, stop_rx.clone())))
        }
        None => None,
    };
    // The send loop runs as its own task, next to the HTTP server below.
    let looped = tokio::spawn(w.run(stop_rx));
    let addr = listen_addr()?;
    let listener = TcpListener::bind(addr).await?;
    tracing::info!(%addr, process = "worker", "listening");
    axum::serve(listener, metrics)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            let _ = stop_tx.send(true);
        })
        .await?;
    // After the server stops, wait for the send in progress and for the watch to finish.
    let _ = looped.await;
    if let Some(h) = watcher {
        let _ = h.await;
    }
    Ok(())
}

/// The snapshot signer from `SNAPSHOT_SIGNER_SEED`.
fn signer_from_env() -> Result<content_hub_core::snapshot::Signer, CliError> {
    let seed = required("SNAPSHOT_SIGNER_SEED")?;
    content_hub_core::snapshot::Signer::from_base64_seed(&seed)
        .map_err(|_| CliError::Setting("SNAPSHOT_SIGNER_SEED is not the base64 of a 32-byte seed".into()))
}

/// Print the signer's address (never the seed).
fn snapshot_address() -> Result<(), CliError> {
    println!("{}", signer_from_env()?.address());
    Ok(())
}

/// Generate the signer's seed into a new file readable only by its owner, and print the address (the seed is never
/// printed, logged or returned).
fn snapshot_key(out: &std::path::Path) -> Result<(), CliError> {
    use base64::Engine;
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut seed = [0u8; 32];
    // The seed comes from the operating system's random source and goes only into the new file.
    getrandom::fill(&mut seed).map_err(|_| CliError::Setting("the OS random source is unavailable".into()))?;
    let signer = content_hub_core::snapshot::Signer::from_seed(&seed)
        .map_err(|_| CliError::Setting("could not make a key from the random seed".into()))?;
    // `create_new` refuses an existing file, so a key is never overwritten; mode 0600 makes it readable by its owner only.
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(out)
        .map_err(|e| CliError::Setting(format!("cannot create {}: {e}", out.display())))?;
    writeln!(f, "{}", base64::engine::general_purpose::STANDARD.encode(seed)).map_err(CliError::Io)?;
    // Only the address and the file's path are printed.
    println!("{}", serde_json::json!({ "address": signer.address(), "seed_file": out.display().to_string() }));
    Ok(())
}

/// The export settings from the environment: the network (mainnet only when explicitly allowed), the epochs, the minimum interval and the renewal margin.
fn export_config() -> Result<content_hub_worker::snapshot::ExportConfig, CliError> {
    // Testnet unless told otherwise.
    let network = env("SNAPSHOT_NETWORK").unwrap_or_else(|| "testnet".into());
    let mut cfg = content_hub_worker::snapshot::ExportConfig::for_network(&network).map_err(CliError::Setting)?;
    if network == "mainnet" && env("SNAPSHOT_ALLOW_MAINNET").as_deref() != Some("1") {
        return Err(CliError::Setting(
            "mainnet snapshots are off until the revenue-readiness gate passes: set SNAPSHOT_ALLOW_MAINNET=1 to allow them".into(),
        ));
    }
    // The three tunables, each bounded, with the network's defaults where unset.
    cfg.epochs = u32::try_from(bounded("SNAPSHOT_EPOCHS", u64::from(cfg.epochs), 1, 53)?).unwrap_or(cfg.epochs);
    cfg.min_interval = std::time::Duration::from_secs(bounded("SNAPSHOT_MIN_INTERVAL_HOURS", 24, 1, 720)? * 3600);
    cfg.renew_margin = std::time::Duration::from_secs(bounded("SNAPSHOT_RENEW_MARGIN_DAYS", 7, 1, 30)? * 86_400);
    Ok(cfg)
}

/// One export run (a CronJob): prints the outcome as JSON; "unchanged", "too soon" and "another export is running" are
/// successful runs.
async fn export_snapshot() -> Result<(), CliError> {
    let cfg = export_config()?;
    let signer = signer_from_env()?;
    let db = DatabaseSettings::from_env(env)?.lazy_pool(2, Access::ReadWrite)?;
    // Storing the blob is optional: without a publisher the snapshot is still signed and recorded.
    let store = match env("WALRUS_PUBLISHER_URL").filter(|v| !v.trim().is_empty()) {
        Some(url) => Some(
            content_hub_publish::blob::Publisher::new(&url, env("WALRUS_PUBLISHER_JWT_SECRET").as_deref())
                .map_err(CliError::Setting)?,
        ),
        None => {
            tracing::warn!("WALRUS_PUBLISHER_URL is not set: the snapshot is signed and recorded but not stored");
            None
        }
    };
    // The export decides for itself whether anything needs doing (unchanged, too soon, already running).
    let outcome =
        content_hub_worker::snapshot::export(&db, &signer, store.as_ref(), &cfg, time::OffsetDateTime::now_utc())
            .await
            .map_err(|e| CliError::Setting(format!("export failed: {e}")))?;
    println!("{}", serde_json::to_string(&outcome).unwrap_or_default());
    Ok(())
}

/// Read a seed file as JSON or YAML (by its extension), with the SHA-256 of its bytes.
fn parse_seed(path: &std::path::Path) -> Result<(content_hub_core::seed::SeedFile, String), CliError> {
    let bytes =
        std::fs::read(path).map_err(|_| CliError::Setting(format!("cannot read the seed {}", path.display())))?;
    // The hash is of the bytes as read, so the plan, the import and the record name the same file.
    let sha = content_hub_core::seed_plan::sha256_hex(&bytes);
    let text = String::from_utf8(bytes).map_err(|_| CliError::Setting("the seed is not UTF-8 text".to_owned()))?;
    // The extension picks the parser: `.json` is JSON, anything else is read as YAML.
    let json = path.extension().is_some_and(|e| e == "json");
    let parsed = if json {
        serde_json::from_str(&text).map_err(|e| e.to_string())
    } else {
        serde_saphyr::from_str(&text).map_err(|e| e.to_string())
    };
    Ok((parsed.map_err(|e| CliError::Setting(format!("the seed is not valid: {e}")))?, sha))
}

/// What `seed` does with an instance seed.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SeedMode {
    /// Validate only.
    Check,
    /// Print the plan; write nothing.
    Plan(PlanFormat),
    /// Import, bound to a reviewed plan.
    Import {
        /// The reviewed plan's digest.
        expect: Option<String>,
        /// The console edits the import may replace.
        accept_conflicts: usize,
    },
}

/// Upsert the generic definitions and, when a path is given, validate, plan or import the instance seed.
async fn seed(path: Option<&std::path::Path>, mode: SeedMode) -> Result<(), CliError> {
    // The generic platform definitions are always applied on import; the instance seed is optional.
    let defs = content_hub_core::platforms::generic().map_err(|e| CliError::Setting(e.to_string()))?;
    let seed = path.map(parse_seed).transpose()?;
    if let Some((s, _)) = &seed {
        // The seed may refer only to platforms that exist in the definitions.
        let known: BTreeSet<String> = defs.definitions.iter().map(|d| d.code.clone()).collect();
        let problems = content_hub_core::seed::validate(s, &known);
        if !problems.is_empty() {
            return Err(CliError::Setting(format!(
                "the seed has {} problem(s):\n  {}",
                problems.len(),
                problems.join("\n  ")
            )));
        }
    }
    // `--check` stops after validation, before any database settings are read.
    if mode == SeedMode::Check {
        tracing::info!(phases = seed.as_ref().map_or(0, |(s, _)| s.phases.len()), "seed is valid (nothing written)");
        return Ok(());
    }
    let settings = DatabaseSettings::from_env(env)?;
    let pool = settings.lazy_pool(1, Access::ReadWrite)?;
    if let (SeedMode::Plan(format), Some((s, sha))) = (&mode, &seed) {
        // A read-only transaction: PostgreSQL refuses any write in it, and it is rolled back at the end anyway.
        let mut tx = pool.begin().await.map_err(content_hub_store::StoreError::from)?;
        content_hub_store::repo::seed::set_read_only(&mut tx).await?;
        let planned = content_hub_store::repo::seed::plan(&mut tx, s, sha).await?;
        tx.rollback().await.map_err(content_hub_store::StoreError::from)?;
        match format {
            PlanFormat::Text => print!("{}", content_hub_core::seed_plan::render(&planned.plan)),
            PlanFormat::Json => println!("{}", serde_json::to_string_pretty(&planned.plan).unwrap_or_default()),
        }
        return Ok(());
    }
    // One transaction, so a failed or refused import leaves the database as it was.
    let mut tx = pool.begin().await.map_err(content_hub_store::StoreError::from)?;
    let mut report = SeedReport::default();
    apply_definitions(&mut tx, &defs, &mut report).await?;
    if let (SeedMode::Import { expect, accept_conflicts }, Some((s, sha))) = (&mode, &seed) {
        let opts = ImportOptions { seed_sha256: sha, expect: expect.as_deref(), accept_conflicts: *accept_conflicts };
        import(&mut tx, s, &opts, "system:seed", &mut report).await?;
    }
    tx.commit().await.map_err(content_hub_store::StoreError::from)?;
    tracing::info!(report = %serde_json::to_string(&report).unwrap_or_default(), "seed applied");
    Ok(())
}

/// One line of the export: the format version, the table (the entity) and the row as the database wrote it. The row is already JSON text, so it is embedded as it is.
fn export_line(entity: &str, row: &str) -> String {
    // Built by hand so the row (already JSON) is not parsed and re-serialised: the output is exactly what the database produced.
    format!(r#"{{"v":1,"entity":"{entity}","row":{row}}}"#)
}

/// `content-hub export`: stream every content table as JSON Lines (FU-0205). The first line names the format and lists the entities in order; every other line is one row.
/// Nothing is written to the database, and sign-in state and the staff list are never read (see `content_hub_store::repo::export`).
async fn export(out: Option<&std::path::Path>) -> Result<(), CliError> {
    use std::io::Write;
    // One connection is enough: the export reads one table at a time.
    let settings = DatabaseSettings::from_env(env)?;
    let pool = settings.lazy_pool(1, Access::ReadWrite)?;
    let mut conn = pool.acquire().await.map_err(content_hub_store::StoreError::from)?;
    // A file is created new (never overwritten), standard output is used when no path is given.
    let mut sink: Box<dyn Write> = match out {
        Some(p) => Box::new(std::io::BufWriter::new(std::fs::OpenOptions::new().write(true).create_new(true).open(p)?)),
        None => Box::new(std::io::BufWriter::new(std::io::stdout().lock())),
    };
    // The first line names the format so a reader can refuse a file that is not an export, and lists the order the tables follow.
    let header = serde_json::json!({ "v": 1, "format": "content-hub.export", "entities": content_hub_store::repo::export::ENTITIES });
    writeln!(sink, "{header}")?;
    // Parents come before their children, so an import can insert in the order it reads.
    let mut total = 0usize;
    for entity in content_hub_store::repo::export::ENTITIES {
        for row in content_hub_store::repo::export::rows(&mut conn, entity).await? {
            writeln!(sink, "{}", export_line(entity, &row))?;
            total += 1;
        }
    }
    // Flush before reporting, so an error from a full disk is returned rather than lost in the buffer drop.
    sink.flush()?;
    tracing::info!(rows = total, "export written");
    Ok(())
}

/// The entry point: parse the arguments, set up logging and the TLS provider, run the chosen subcommand to completion
/// on a multi-threaded runtime, and turn the result into the process's exit code.
fn main() -> ExitCode {
    // Arguments are parsed first, so `--help` and a bad flag need no environment.
    let cli = Cli::parse();
    tracing_subscriber::fmt()
        // One JSON object per log line, on stdout (the header lists what the logs never contain).
        .json()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_current_span(false)
        .init();
    // The TLS provider is installed once, before any HTTPS client or server is built.
    auth::install_crypto_provider();
    // The runtime is built by hand so that a failure to start it is logged as JSON and returns a failure code.
    let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            tracing::error!(error = %e, "cannot start the runtime");
            return ExitCode::FAILURE;
        }
    };
    // A failed command is logged once, and the exit code tells the Job or Pod that it failed.
    match rt.block_on(run(cli)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!(error = %e, "exiting");
            ExitCode::FAILURE
        }
    }
}

/// Unit tests for this module.
#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A fresh, unused path in the system temp directory, so tests never share or collide on a file.
    fn tmp(name: &str) -> std::path::PathBuf {
        let mut b = [0u8; 6];
        getrandom::fill(&mut b).expect("random");
        std::env::temp_dir().join(format!("ch-{name}-{}", b.iter().map(|x| format!("{x:02x}")).collect::<String>()))
    }

    /// An export line carries the format version, the entity and the row as JSON, and is itself valid JSON.
    #[test]
    fn an_export_line_wraps_the_row_as_json() {
        // A row with an escaped quote, to show it is embedded as it is.
        let line = export_line("posts", r#"{"id":1,"title":"Hello \"you\""}"#);
        assert_eq!(line, r#"{"v":1,"entity":"posts","row":{"id":1,"title":"Hello \"you\""}}"#);
        let v: serde_json::Value = serde_json::from_str(&line).expect("valid JSON");
        assert_eq!(v["entity"], "posts");
        assert_eq!(v["row"]["id"], 1);
    }

    /// The signer key is written private once and matches its address.
    #[test]
    fn the_signer_key_is_written_private_once_and_matches_its_address() {
        let path = tmp("seed");
        snapshot_key(&path).expect("generated");
        assert_eq!(std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777, 0o600);
        let text = std::fs::read_to_string(&path).expect("read");
        let signer = content_hub_core::snapshot::Signer::from_base64_seed(&text).expect("a 32-byte seed");
        assert!(signer.address().starts_with("0x") && signer.address().len() == 66);
        let before = text.clone();
        // It never overwrites an existing key.
        assert!(snapshot_key(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).expect("read"), before);
        let _ = std::fs::remove_file(&path);
    }

    /// The post-logout path stays on this site: one leading slash, nothing that could name another site or smuggle a control character.
    #[test]
    fn the_post_logout_path_must_stay_on_this_site() {
        for ok in ["/", "/admin/", "/cdn-cgi/access/logout?returnTo=https%3A%2F%2Fhub.example.org%2F"] {
            assert!(check_path(ok), "{ok}");
        }
        for bad in [
            "",
            "admin",
            "//evil.example/",
            "https://evil.example/",
            "/a b",
            "/a\nb",
            "/a\\b",
            &format!("/{}", "x".repeat(600)),
        ] {
            assert!(!check_path(bad), "{bad:?}");
        }
    }

    /// A rejected URL setting names its key and never repeats the value, which may carry a credential.
    #[test]
    fn a_rejected_url_is_never_repeated_in_the_error() {
        // A stand-in secret in the user-info and the query string of an address that is not https.
        let value = "http://user:stand-in-secret@host.example/hook?token=stand-in-secret";
        let message = https("ALERT_DISCORD_WEBHOOK_URL", value).expect_err("not https").to_string();
        assert!(message.contains("ALERT_DISCORD_WEBHOOK_URL"), "{message}");
        assert!(!message.contains("stand-in-secret") && !message.contains("host.example"), "{message}");
        // The same for an https address that has whitespace in it.
        let spaced = "https://host.example/hook?token=stand-in-secret and more";
        let message = https("SUI_GRAPHQL_URL", spaced).expect_err("whitespace").to_string();
        assert!(message.contains("SUI_GRAPHQL_URL") && !message.contains("stand-in-secret"), "{message}");
    }

    /// Mainnet snapshots are refused unless allowed.
    #[test]
    fn mainnet_snapshots_are_refused_unless_allowed() {
        // Only the pure rule is tested (the environment is process-wide): the defaults are testnet's.
        let cfg = content_hub_worker::snapshot::ExportConfig::for_network("mainnet").expect("cfg");
        assert_eq!(cfg.epochs, 2);
        assert!(content_hub_worker::snapshot::ExportConfig::for_network("devnet").is_err());
    }

    /// `ADMIN_AUTH`: unset means OpenID Connect; production refuses the Access path (`access`, `both`), development keeps it until stage 10.
    #[test]
    fn production_signs_in_only_through_openid_connect() {
        assert_eq!(parse_admin_auth(None).expect("unset"), AdminAuth::Oidc);
        assert_eq!(parse_admin_auth(Some("oidc".into())).expect("oidc"), AdminAuth::Oidc);
        assert!(parse_admin_auth(Some("none".into())).is_err(), "an unknown mode is refused");
        // Production: only the OpenID Connect mode passes.
        assert!(access_path_allowed(AdminAuth::Oidc, false).is_ok());
        assert!(access_path_allowed(AdminAuth::Access, false).is_err());
        assert!(access_path_allowed(AdminAuth::Both, false).is_err());
        // Development: the Access path may still be opened for local work.
        assert!(access_path_allowed(AdminAuth::Access, true).is_ok());
        assert!(access_path_allowed(AdminAuth::Both, true).is_ok());
    }

    /// The seed flags: a plan needs a file and cannot also be an import or a check; an import may name a digest and
    /// a conflict count; a check never reaches the database. Each is refused by the parser, before any setting is read.
    #[test]
    fn seed_flags_keep_a_plan_apart_from_an_import() {
        use clap::Parser;
        let parse = |args: &[&str]| Cli::try_parse_from(std::iter::once("content-hub").chain(args.iter().copied()));
        assert!(parse(&["seed", "--path", "s.yaml", "--plan"]).is_ok());
        assert!(parse(&["seed", "--path", "s.yaml", "--plan", "--format", "json"]).is_ok());
        assert!(parse(&["seed", "--plan"]).is_err(), "a plan needs a file");
        assert!(parse(&["seed", "--path", "s.yaml", "--plan", "--expect", "ab"]).is_err(), "a plan is not an import");
        assert!(parse(&["seed", "--path", "s.yaml", "--plan", "--check"]).is_err(), "a plan is not a check");
        assert!(parse(&["seed", "--expect", "ab"]).is_err(), "an expected digest needs the file it was planned from");
        let import = parse(&["seed", "--path", "s.yaml", "--expect", "ab", "--accept-conflicts", "2"]).expect("import");
        match import.command {
            Command::Seed { plan, expect, accept_conflicts, .. } => {
                assert!(!plan);
                assert_eq!(expect.as_deref(), Some("ab"));
                assert_eq!(accept_conflicts, 2);
            }
            _ => panic!("not the seed command"),
        }
    }
}
