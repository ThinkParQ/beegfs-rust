use anyhow::{Context, Result, anyhow, bail};
use log::LevelFilter;
use mgmtd::config::{Config, ConnProtocol, LogTarget, TokenScope};
use mgmtd::db::{self};
use mgmtd::license::LicenseVerifier;
use mgmtd::settings::{self, Setting};
use mgmtd::{StaticInfo, start};
use shared::conn::ConnCrypto;
use shared::conn::beecrypt::{KeyPair, KeyPairId, KeyType};
use shared::journald_logger;
use shared::nic::check_ipv6;
use shared::types::AuthSecret;
use std::backtrace::{Backtrace, BacktraceStatus};
use std::fmt::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::{fs, panic};
use tokio::signal::unix::{SignalKind, signal};
use uuid::Uuid;
use zeroize::Zeroizing;

fn load_conn_crypto(config: &Config) -> Result<Option<ConnCrypto>> {
    let Some(mode) = config.conn_protocol.mode() else {
        return Ok(None);
    };

    let path = &config.conn_key_file;

    let pem = Zeroizing::new(fs::read(path).with_context(|| {
        format!("Could not read connection key file {path:?}. Create it with --generate-key")
    })?);
    let keypair = KeyPair::load(&pem)
        .map_err(|err| anyhow!("Loading connection key file {path:?} failed: {err}"))?;

    let kx_group = config.conn_key_exchange_groups;

    log::warn!(
        "Using connection protocol {:?} with key exchange groups {} and key pair ID {}",
        config.conn_protocol,
        kx_group.resolve(mode),
        keypair.id()
    );

    Ok(Some(ConnCrypto::new(mode, kx_group, keypair)))
}

fn generate_key_file(path: &Path) -> Result<KeyPairId> {
    let pem = KeyPair::generate(KeyType::P384)
        .map_err(|err| anyhow!("Generating connection key pair failed: {err}"))?;
    let keypair = KeyPair::load(pem.as_bytes())
        .map_err(|err| anyhow!("Loading the generated key pair failed: {err}"))?;

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Could not create directory {parent:?}"))?;
    }

    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("Could not create connection key file {path:?}"))?;
    std::io::Write::write_all(&mut file, pem.as_bytes())
        .with_context(|| format!("Could not write connection key file {path:?}"))?;

    println!("Generated key pair at {path:?}:\n{}", keypair.id());

    Ok(keypair.id())
}

fn generate_key(config: &Config, path: &str) -> Result<()> {
    let path = if path.is_empty() {
        config.conn_key_file.as_path()
    } else {
        Path::new(path)
    };

    generate_key_file(path)?;
    Ok(())
}

fn ensure_key_file(path: &Path) -> Result<()> {
    if path.try_exists()? {
        println!("Using existing key file {path:?}");
        return Ok(());
    }

    generate_key_file(path)?;
    Ok(())
}

fn main() -> Result<(), i32> {
    inner_main().map_err(|err| {
        log::error!("{err:#}");
        eprintln!("{err:#}");
        1
    })?;

    Ok(())
}

/// Management main function.
///
/// The binary related setup is made here, before execution is passed to the actual app.
fn inner_main() -> Result<()> {
    panic::set_hook(Box::new(panic_handler));

    let (user_config, info_log) = mgmtd::config::load_and_parse()?;

    let config_entries = mgmtd::settings::parse_assignments(&user_config.set_config)
        .context("Invalid --set-config")?;

    if user_config.init || user_config.import_from_v7.is_some() {
        init_db(
            &user_config.db_file,
            user_config.import_from_v7.as_deref(),
            user_config.fs_uuid,
            &config_entries,
        )?;

        ensure_key_file(&user_config.conn_key_file)?;

        return Ok(());
    }

    if let Some(path) = &user_config.generate_key {
        return generate_key(&user_config, path);
    }

    if let Some(scope) = user_config.generate_identity_token {
        return generate_identity_token(&user_config, scope);
    }

    if !config_entries.is_empty() {
        return set_config(&user_config, &config_entries);
    }

    if user_config.upgrade {
        println!(
            "--upgrade is deprecated. Upgrading the database now happens automatically \
on running the management. Exiting."
        );
        return Ok(());
    }

    // Daemonization
    // It has to happen as early as possible to make sure all the logs go into the redirected
    // stderr file. This also means there is no success or failure indication, except for the
    // daemonization itself.
    if user_config.daemonize {
        std::fs::create_dir_all(
            user_config
                .daemonize_pid_file
                .parent()
                .ok_or_else(|| anyhow!("File does not have a parent folder"))?,
        )?;
        let daemonize = daemonize::Daemonize::new().pid_file(&user_config.daemonize_pid_file);
        daemonize.start().context("Daemonization failed")?;
    }

    // Initialize logging
    match user_config.log_target {
        LogTarget::Stderr => env_logger::Builder::from_env(
            env_logger::Env::default()
                .default_filter_or(LevelFilter::from(user_config.log_level.clone()).as_str()),
        )
        .format_target(false)
        .try_init()
        .context("Env logger initialization failed")?,

        LogTarget::Journald => journald_logger::init(user_config.log_level.clone().into())
            .context(
                "Journald logger initialization failed. Check that systemd is available \
                and running or choose a different log target",
            )?,
    }

    log::info!("BeeGFS version: {}", mgmtd::version_str());

    // late log info from load_and_parse
    for l in info_log {
        log::info!(target: "mgmtd::config", "{l}");
    }

    if let Err(err) = fs::metadata(&user_config.db_file) {
        anyhow::bail!(
            "No accessible database file found at {:?}: {err}
If you want to initialize a new system, refer to --help or doc.beegfs.io.",
            user_config.db_file,
        );
    }

    let auth_secret =
        if !user_config.auth_disable && user_config.conn_protocol == ConnProtocol::Legacy {
            let secret = std::fs::read(&user_config.auth_file).with_context(|| {
                format!(
                    "Could not open authentication file {:?}",
                    user_config.auth_file
                )
            })?;
            Some(AuthSecret::hash_from_bytes(secret))
        } else {
            None
        };

    let conn_crypto = load_conn_crypto(&user_config)?;

    let use_ipv6 = check_ipv6(user_config.beemsg_port, !user_config.ipv6_disable);
    let network_addrs = shared::nic::query_nics(&user_config.interfaces, use_ipv6)?;

    // Configure the tokio runtime
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(16 * 1024 * 1024)
        .max_blocking_threads(user_config.max_blocking_threads)
        .build()?;

    // Load the licensing library
    //
    // SAFETY:
    // There is no way to verify that the user loaded dynamic library matches the
    // requirements of LicenseVerifier. After all, users can load anything they
    // want. Therefore, this is just not safe to do from the Rust compilers
    // perspective and loading anything with non-matching fp signatures or not
    // behaving as expected will lead to undefined behavior.
    let license = unsafe { LicenseVerifier::with_lib(&user_config.license_lib_file) };

    // Run the tokio executor
    rt.block_on(async move {
        // Start the actual daemon
        let run = start(
            StaticInfo {
                use_ipv6,
                user_config,
                auth_secret,
                conn_crypto,
                network_addrs,
            },
            license,
        )
        .await?;

        // Mgmtds systemd unit is set to service type "notify". Here we send out the
        // notification that the service has completed startup and is ready for serving
        let _ = sd_notify::notify(&[sd_notify::NotifyState::Ready]);

        run.wait_for_shutdown(wait_for_shutdown_signal).await;

        Ok(())
    })
}

/// Create and initialize a new database.
///
/// Optionally import v7 data from the given path. Optionally the FsUUID can be specified otherwise
/// it will be autogenerated. The database file is only written to disk if initialization succeeds.
/// This is called before the logger is initialized, so logging from here will do nothing.
fn init_db(
    db_file: &Path,
    v7_path: Option<&Path>,
    fs_uuid: Option<Uuid>,
    config_entries: &[(Setting, String)],
) -> Result<()> {
    let mut conn = sqlite::open_in_memory()?;

    // Create db in memory
    let (version, admin_token) = (|| -> Result<_> {
        let tx = conn.transaction()?;

        let version =
            sqlite::migrate_schema(&tx, db::MIGRATIONS).context("Creating schema failed")?;
        db::initial_entries(&tx, fs_uuid).context("Creating initial entries failed")?;

        if let Some(v7_path) = v7_path {
            db::import_v7(&tx, v7_path).context("v7 management data import failed")?;
        }

        for (setting, value) in config_entries {
            settings::set(&tx, *setting, value)?;
        }

        let admin_token =
            mgmtd::create_identity_token(&tx, TokenScope::Admin, false, Some("--init"))
                .context("Creating the admin identity token failed")?;

        tx.commit()?;
        Ok((version, admin_token))
    })()
    .context("Initializing database failed")?;

    // Import into memory succeeded, now write it to disk
    (|| -> Result<_> {
        std::fs::create_dir_all(
            db_file
                .parent()
                .ok_or_else(|| anyhow!("File does not have a parent folder"))?,
        )?;
        std::fs::File::create_new(db_file)?;
        conn.backup(
            rusqlite::MAIN_DB,
            db_file,
            None::<fn(rusqlite::backup::Progress)>,
        )
        .inspect_err(|_| {
            if let Err(err) = std::fs::remove_file(db_file) {
                println!("Cleaning up {db_file:?} failed: {err}");
            }
        })?;

        Ok(())
    })()
    .with_context(|| format!("Creating database file {db_file:?} failed"))?;

    print!("Created new database version {version} at {db_file:?}.");
    if let Some(v7_path) = v7_path {
        println!(
            " Successfully imported v7 management data from {v7_path:?}.

IMPORTANT: The import only contains managements data store, no configuration from \
beegfs-mgmtd.conf. Before starting the management, you must MANUALLY transfer your old settings \
(if they still apply) to the new config file (/etc/beegfs/beegfs-mgmtd.toml by default)."
        );
    } else {
        println!();
    }

    print_config_entries(config_entries);
    print_identity_token(&admin_token, TokenScope::Admin, false);

    Ok(())
}

fn print_config_entries(config_entries: &[(Setting, String)]) {
    for (setting, value) in config_entries {
        println!("Set config {} = {value}", setting.name());
    }
}

fn set_config(config: &Config, config_entries: &[(Setting, String)]) -> Result<()> {
    let mut conn = sqlite::open(&config.db_file)
        .with_context(|| format!("Opening database file {:?} failed", config.db_file))?;
    let tx = conn.transaction()?;

    if sqlite::check_schema(&tx, db::MIGRATIONS)? {
        bail!("The database schema is outdated. Start the management once to upgrade it");
    }

    for (setting, value) in config_entries {
        settings::set(&tx, *setting, value)?;
    }
    tx.commit()?;

    print_config_entries(config_entries);
    Ok(())
}

fn generate_identity_token(config: &Config, scope: TokenScope) -> Result<()> {
    let mut conn = sqlite::open(&config.db_file)
        .with_context(|| format!("Opening database file {:?} failed", config.db_file))?;
    let tx = conn.transaction()?;

    if sqlite::check_schema(&tx, db::MIGRATIONS)? {
        bail!("The database schema is outdated. Start the management once to upgrade it");
    }

    let token = mgmtd::create_identity_token(
        &tx,
        scope,
        config.identity_token_reusable,
        Some("--generate-identity-token"),
    )?;
    tx.commit()?;

    print_identity_token(&token, scope, config.identity_token_reusable);

    if config.conn_protocol == ConnProtocol::Legacy {
        println!(
            "Note: Identity tokens are only used with a non-legacy conn-protocol, the current \
configuration uses \"legacy\"."
        );
    }

    Ok(())
}

fn print_identity_token(token: &str, scope: TokenScope, reusable: bool) {
    let scope = match scope {
        TokenScope::Client => "client",
        TokenScope::Admin => "admin",
    };
    let usage = if reusable { "reusable" } else { "one-time" };

    println!(
        "Created a {usage} {scope} identity token. It is not shown again, store it now:\n\
{token}\n"
    );
}

fn panic_handler(info: &std::panic::PanicHookInfo) {
    let backtrace = Backtrace::capture();

    let mut s = format!("PANIC: {info}");
    if backtrace.status() == BacktraceStatus::Captured {
        let _ = write!(s, "\n\nBACKTRACE:\n{backtrace}");
    }

    if log::log_enabled!(log::Level::Error) {
        log::error!("{s}");
    } else {
        eprintln!("{s}");
    }
}

async fn wait_for_shutdown_signal() {
    let mut sig_int = signal(SignalKind::interrupt()).expect("Failed to install signal handler");
    let mut sig_term = signal(SignalKind::terminate()).expect("Failed to install signal handler");

    tokio::select! {
        _ = sig_int.recv() => {}
        _ = sig_term.recv() => {}
    }
}
