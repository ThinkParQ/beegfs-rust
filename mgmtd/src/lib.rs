//! The BeeGFS management service

mod app;
mod bee_msg;
mod cap_pool;
pub mod config;
pub mod db;
mod error;
mod grpc;
pub mod license;
pub use bee_msg::create_identity_token;
mod quota;
pub mod settings;
mod timer;
mod types;

use crate::app::RuntimeApp;
use crate::config::Config;
use anyhow::{Context, Result, anyhow};
use app::App;
use db::config::Config as dbConfig;
use db::node_nic::ReplaceNic;
use license::LicenseVerifier;
use protobuf::license::CertType;
use shared::bee_msg::target::RefreshTargetStates;
use shared::conn::beecrypt::KeyPairId;
use shared::conn::outgoing::{OutgoingCrypto, PeerIdLookup, Pool};
use shared::conn::{ConnCrypto, incoming};
use shared::nic::Nic;
use shared::run_state::{self, RunStateControl};
use shared::types::{AuthSecret, MGMTD_UID, NicType, NodeId, NodeType, Uid};
use sqlite::TransactionExt;
use sqlite_check::sql;
use std::collections::HashSet;
use std::future::Future;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::time::Instant;
use types::SqliteEnumExt;

/// Contains information that is obtained at the start of the app and then never changes again.
#[derive(Debug)]
pub struct StaticInfo {
    pub user_config: Config,
    pub auth_secret: Option<AuthSecret>,
    pub conn_crypto: Option<ConnCrypto>,
    pub network_addrs: Vec<Nic>,
    pub use_ipv6: bool,
}

/// Starts the management service.
///
/// Opens the necessary connections and starts all the tasks that provide the functionality of this
/// program. This is supposed to be called by the binary in main.rs, but could also be run in a
/// testing context without involving a standalone binary.
///
/// # Return behavior
/// Returns after all setup work is done and all tasks are started. The caller is responsible for
/// keeping the shutdown control handle and send a shutdown request when the program shall
/// be terminated.
pub async fn start(info: StaticInfo, license: LicenseVerifier) -> Result<RunControl> {
    // Initialization

    let (run_state, run_state_control) = run_state::new();

    // Static configuration which doesn't change at runtime
    let info = Box::leak(Box::new(info));

    let beemsg_serve_addr = SocketAddr::new(
        if info.use_ipv6 {
            Ipv6Addr::UNSPECIFIED.into()
        } else {
            Ipv4Addr::UNSPECIFIED.into()
        },
        info.user_config.beemsg_port,
    );

    // UDP socket for in- and outgoing messages
    let udp_socket = Arc::new(UdpSocket::bind(beemsg_serve_addr).await?);

    let db = sqlite::Connections::new(info.user_config.db_file.as_path());

    // Node address store and connection pool
    let conn_pool = Pool::new(
        udp_socket.clone(),
        info.user_config.connection_limit,
        info.auth_secret,
        info.conn_crypto.clone().map(|crypto| OutgoingCrypto {
            crypto,
            peer_ids: Arc::new(DbPeerIds(db.clone())),
        }),
        info.use_ipv6,
    );

    let need_migration = db
        .read_tx(|tx| Ok(sqlite::check_schema(tx, db::MIGRATIONS)))
        .await??;

    if need_migration {
        migrate_db_schema(&db).await?;
    }

    log::info!(
        "Opened database at {:?}",
        info.user_config.db_file.as_path()
    );

    db.write_tx(|tx| {
        // Update management node entry in db
        db::node::update(tx, MGMTD_UID, info.user_config.beemsg_port, None)?;

        // Update management nics entry in db
        db::node_nic::replace(
            tx,
            MGMTD_UID,
            info.network_addrs.iter().map(|e| ReplaceNic {
                nic_type: NicType::Tcp,
                addr: &e.address,
                name: e.name.as_str().into(),
            }),
        )
    })
    .await?;

    let prev_trial_serial: Option<String> = db
        .read_tx(|tx| db::config::get(tx, db::config::Config::TrialSerial))
        .await?;

    // Load and verify license certificate
    match license
        .load_and_verify_license_cert(
            &info.user_config.license_cert_file,
            prev_trial_serial.as_deref(),
        )
        .await
    {
        Ok(serial) => {
            if license
                .get_license_cert_data()?
                .data
                .is_some_and(|d| d.r#type() == CertType::Trial)
                && prev_trial_serial.is_none()
            {
                db.write_tx(|tx| db::config::set(tx, dbConfig::TrialSerial, serial))
                    .await?;
            }
        }
        Err(err) => log::warn!(
            "Loading and verifying license certificate failed. \
                Licensed features will be unavailable: {err}"
        ),
    };

    // Fill node addrs store from db
    db.read_tx(db::node_nic::get_all_addrs)
        .await?
        .into_iter()
        .for_each(|a| conn_pool.replace_node_addrs(a.0, a.1));

    // This is used to signal a client that pulled its state back to the RunControl
    let (shutdown_client_tx, shutdown_client_rx) = mpsc::channel(16);

    // Combines all handles for sharing between tasks
    let app = RuntimeApp::new(
        conn_pool,
        db,
        license,
        info,
        run_state.clone_weak(),
        shutdown_client_tx,
    );

    // Listen for incoming TCP connections
    // Fall back to ipv4 socket if ipv6 is not available
    incoming::listen_tcp(
        beemsg_serve_addr,
        app.clone(),
        info.auth_secret.is_some() && info.conn_crypto.is_none(),
        info.conn_crypto.clone(),
        run_state.clone(),
    )
    .await?;

    // Recv UDP datagrams
    incoming::recv_udp(udp_socket, app.clone(), run_state.clone())?;

    // Run the timers
    timer::start_tasks(app.clone(), run_state.clone());

    // Start gRPC service
    grpc::serve(app.clone(), run_state)?;

    Ok(RunControl {
        app: app.clone(),
        run_state_control,
        shutdown_client_rx,
    })
}

#[derive(Debug)]
struct DbPeerIds(sqlite::Connections);

impl PeerIdLookup for DbPeerIds {
    fn expected_peer_ids(
        &self,
        node_uid: Uid,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<KeyPairId>>> + Send + '_>> {
        Box::pin(async move {
            let keys: Vec<String> = self
                .0
                .read_tx(move |tx| {
                    tx.query_map_collect(
                        sql!(
                            "SELECT k.key FROM nodes AS n
                            INNER JOIN keys AS k USING (identity_id)
                            WHERE n.node_uid = ?1
                            ORDER BY k.key_id"
                        ),
                        [node_uid],
                        |row| row.get(0),
                    )
                    .map_err(Into::into)
                })
                .await?;

            keys.into_iter()
                .map(|key| {
                    key.parse()
                        .map_err(|err| anyhow!("Invalid key pair ID {key} in database: {err}"))
                })
                .collect()
        })
    }
}

/// Db schema migration
async fn migrate_db_schema(db: &sqlite::Connections) -> Result<()> {
    log::warn!("The database needs to be migrated. Applying migrations...");

    db.conn(|conn| {
        let backup_file = sqlite::backup_db(conn)?;
        log::warn!("Old database backed up to {backup_file:?}");
        Ok(())
    })
    .await?;

    let version = db
        .write_tx(|tx| {
            sqlite::migrate_schema(tx, db::MIGRATIONS)
                .with_context(|| "Migrating database schema failed")
        })
        .await?;

    log::warn!("Database automatically migrated to version {version}");
    Ok(())
}

/// Controls the running application.
#[derive(Debug)]
pub struct RunControl {
    app: RuntimeApp,
    run_state_control: RunStateControl,
    shutdown_client_rx: mpsc::Receiver<ClientPulledStateNotification>,
}

/// Represents a client having pulled meta or storage states. Clients pull them separately, and to
/// skip the wait on shutdown we need to be sure that both have been received.
pub type ClientPulledStateNotification = (NodeType, NodeId);

impl RunControl {
    /// Waits for the provided future to complete before initiating shutdown. Completes after
    /// shutdown is done.
    pub async fn wait_for_shutdown<F, R>(mut self, shutdown_signal: F)
    where
        F: Fn() -> R,
        R: Future,
    {
        log::warn!("Waiting for shutdown signal ...");
        shutdown_signal().await;
        log::warn!("Received shutdown signal");

        // Set pre shutdown state to freeze the relevant system state - message handlers that do
        // modify e.g. target states should now deny change.
        self.run_state_control.pre_shutdown();

        let client_list: HashSet<ClientPulledStateNotification> = self
            .app
            .db
            .read_tx(move |tx| {
                let buddy_groups: i64 =
                    tx.query_row(sql!("SELECT COUNT(*) FROM buddy_groups"), [], |row| {
                        row.get(0)
                    })?;

                if buddy_groups == 0 {
                    return Ok(HashSet::new());
                }

                // Build the client list as a cartesian product `client_id x node_type` as each
                // client updates its state separately for meta and storage and we
                // have to wait until both have been pulled.
                let clients = tx.query_map_collect(
                    sql!(
                        "SELECT n.node_id, t.node_type FROM client_nodes AS n
                        CROSS JOIN node_types AS t
                        WHERE t.name IN ('meta', 'storage')"
                    ),
                    [],
                    |row| Ok((NodeType::from_row(row, 1)?, row.get(0)?)),
                )?;

                Ok(clients)
            })
            .await
            .unwrap_or_default();

        // We only need to wait in pre shutdown if there are clients mounted AND buddy groups exist
        // in the system. Otherwise, nothing bad can happen.
        if !client_list.is_empty() {
            log::warn!(
                "Buddy groups are in use and clients are registered - \
                waiting for all clients to pull state (timeout after {:?}) ...",
                self.app.info.user_config.node_offline_timeout
            );

            // Let the nodes pull the new states as soon as possible
            self.app.send_notifications(
                &[NodeType::Client, NodeType::Meta, NodeType::Storage],
                RefreshTargetStates {
                    ack_id: b"".to_vec(),
                },
            );

            tokio::select! {
                // Wait for all clients having downloaded the state
                _ = self.wait_for_clients(client_list) => {}
                // or wait for another shutdown signal
                _ = shutdown_signal() => {}
            }
        }

        log::warn!("Waiting for all tasks to complete ... ");

        tokio::select! {
            // Wait for all tasks dropping the RunState handles
            _ = self.run_state_control.shutdown() => {
                log::warn!("Shutdown completed");
            }
            // or wait for another shutdown signal
            _ = shutdown_signal() => {
                log::warn!("Shutdown forced");
            }
        }
    }

    /// Waits until every client in `client_list` has been received to the `self.shutdown_client_`
    async fn wait_for_clients(&mut self, mut client_list: HashSet<ClientPulledStateNotification>) {
        let deadline = Instant::now() + self.app.info.user_config.node_offline_timeout;

        let receive_client_ids = async {
            while let Some(client_id) = self.shutdown_client_rx.recv().await {
                client_list.remove(&client_id);

                if client_list.is_empty() {
                    break;
                }
            }
        };

        tokio::select! {
            // Wait for all clients having downloaded the state
            _ = receive_client_ids => {}
            // or wait for the deadline
            _ = tokio::time::sleep_until(deadline) => {}
        }

        // If the receive loop exited due to error (e.g. all senders being dropped), we just wait
        if !client_list.is_empty() {
            tokio::time::sleep_until(deadline).await;
        }
    }
}

/// Constructs a version str from the `VERSION` environment variable at compile time
pub const fn version_str() -> &'static str {
    match option_env!("VERSION") {
        Some(version) => version,
        None => "undefined",
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[tokio::test]
    async fn expected_peer_ids() {
        let db = db::test::setup_with_test_data().await;
        let ids: Vec<KeyPairId> = ["a", "b", "c"]
            .iter()
            .map(|c| format!("sha256:{}", c.repeat(64)).parse().unwrap())
            .collect();

        db.write_tx({
            let keys: Vec<String> = ids.iter().map(ToString::to_string).collect();
            move |tx| {
                tx.execute(
                    sql!("INSERT INTO identities (identity_id) VALUES (1), (2)"),
                    [],
                )?;
                tx.execute(
                    sql!("INSERT INTO keys (key, identity_id) VALUES (?1, 1), (?2, 2), (?3, 1)"),
                    [&keys[0], &keys[1], &keys[2]],
                )?;
                tx.execute(
                    sql!("UPDATE nodes SET identity_id = 1 WHERE node_uid = 101001"),
                    [],
                )?;
                tx.execute(
                    sql!("UPDATE nodes SET identity_id = 2 WHERE node_uid = 101002"),
                    [],
                )?;
                Ok(())
            }
        })
        .await
        .unwrap();

        let lookup = DbPeerIds(db);
        assert_eq!(
            lookup.expected_peer_ids(101001.into()).await.unwrap(),
            vec![ids[0], ids[2]]
        );
        assert_eq!(
            lookup.expected_peer_ids(101002.into()).await.unwrap(),
            vec![ids[1]]
        );
        assert!(
            lookup
                .expected_peer_ids(101003.into())
                .await
                .unwrap()
                .is_empty()
        );
    }
}
