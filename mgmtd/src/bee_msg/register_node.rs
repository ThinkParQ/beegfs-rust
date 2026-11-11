use super::*;
use crate::db::node_nic::{ReplaceNic, map_bee_msg_nics};
use db::misc::MetaRoot;
use protobuf::license::VerifyResult;
use rusqlite::params;
use shared::bee_msg::node::*;
use shared::types::{NodeId, TargetId};
use std::net::SocketAddr;
use std::sync::Arc;

const COMPATFLAG_CLIENT_SUPPORTS_REGREJ: u8 = 1;
const COMPATFLAG_NODE_HAS_HEARTBEAT_PATCH: u8 = 2;

impl HandleWithResponse for RegisterNode {
    type Response = RegisterNodeResp;

    async fn handle(self, app: &impl App, req: &mut impl Request) -> Result<Self::Response> {
        let compat_flags = req.header().msg_compat_feature_flags;
        let reject = (compat_flags & COMPATFLAG_CLIENT_SUPPORTS_REGREJ) != 0;

        // Warn about
        if (compat_flags & COMPATFLAG_NODE_HAS_HEARTBEAT_PATCH) == 0 {
            log::warn!(
                "{:?} node {} at {:?} accepts node updates from unauthenticated heartbeats \
and is vulnerable to node impersonation. Upgrade it to a version with the fix.",
                self.node_type,
                self.node_id,
                req.addr(),
            );
        }

        // If management is in pre-shutdown mode, we don't want to make changes anymore or accept
        // new nodes, but still want to answer the request to existing nodes. This prevents clients
        // from hanging forever during shutdown due to the TRY_AGAIN response.
        let node_id = if app.is_pre_shutdown() {
            let node = if self.node_id != 0 && self.node_type == NodeType::Client {
                app.read_tx(move |tx| {
                    try_resolve_num_id(tx, EntityType::Node, self.node_type, self.node_id)
                })
                .await?
            } else {
                None
            };

            match node {
                Some(n) => n.num_id(),
                None => bail!(PreShutdownError {}),
            }
        } else {
            update_node(self, app, reject).await?
        };

        let fs_uuid: String = app
            .read_tx(|tx| db::config::get(tx, db::config::Config::FsUuid))
            .await?
            .ok_or_else(|| anyhow!("Could not read file system UUID from database"))?;

        Ok(RegisterNodeResp {
            node_num_id: node_id,
            grpc_port: app.static_info().user_config.grpc_port,
            fs_uuid: fs_uuid.into_bytes(),
        })
    }
}

// Maximum number of clients that can register if license verification fails or license is invalid
const MAX_NUM_CLIENTS: u32 = 5;

/// Processes incoming node information. Registers new nodes if config allows it
async fn update_node(msg: RegisterNode, app: &impl App, reject: bool) -> Result<NodeId> {
    let nics = msg.nics.clone();
    let requested_node_id = msg.node_id;
    let registration_disable = app.static_info().user_config.registration_disable;

    let licensed_clients: Option<u32> = if msg.node_type == NodeType::Client {
        match app.get_license_cert_data() {
            Ok(r) => match r.result() {
                // If license is valid, no limit to client count
                VerifyResult::VerifyValid => None,
                // no license file loaded, limit number of clients to NUM_CLIENTS
                VerifyResult::VerifyError => Some(MAX_NUM_CLIENTS),
                // license file was loaded and is outside validity period
                VerifyResult::VerifyInvalid => None,
                _ => {
                    log::debug!(
                        "Unexpected error during license verification, limiting number of clients to {MAX_NUM_CLIENTS}: {0}",
                        r.message
                    );
                    Some(MAX_NUM_CLIENTS)
                }
            },
            Err(e) => {
                log::debug!(
                    "Error during license verification, limiting number of clients to {MAX_NUM_CLIENTS}: {e:#}",
                );
                Some(MAX_NUM_CLIENTS)
            }
        }
    } else {
        // not a client registration, so not going to be used anyway. But let's be defensive
        Some(MAX_NUM_CLIENTS)
    };

    let licensed_machines = match app.get_licensed_machines() {
        Ok(n) => n,
        Err(err) => {
            log::debug!(
                "Could not obtain number of licensed machines, defaulting to unlimited: {err:#}"
            );
            u32::MAX
        }
    };

    let (node, meta_root, is_new, changed) = app
        .write_tx_no_sync(move |tx| {
            let node = if msg.node_id == 0 {
                // No node ID given => new node
                None
            } else {
                // If Some is returned, the node with node_id already exists
                try_resolve_num_id(tx, EntityType::Node, msg.node_type, msg.node_id)?
            };

            let machine_uuid = if matches!(msg.node_type, NodeType::Meta | NodeType::Storage)
                && !msg.machine_uuid.is_empty()
            {
                Some(std::str::from_utf8(&msg.machine_uuid)?)
            } else {
                None
            };

            if let Some(machine_uuid) = machine_uuid
                && db::node::count_machines(tx, machine_uuid, node.as_ref().map(|n| n.uid))?
                    >= licensed_machines
            {
                bail!("Licensed machine limit reached. Node registration denied.");
            }

            let new_alias_or_reg_token = String::from_utf8(msg.node_alias)?;

            let (node, is_new, changed) = if let Some(node) = node {
                // Existing node, update data
                let old_port: Port = tx.query_row(
                    sql!("SELECT port FROM nodes WHERE node_uid = ?1"),
                    [node.uid],
                    |row| row.get(0),
                )?;
                let old_nics: Vec<Nic> =
                    map_bee_msg_nics(db::node_nic::get_with_node(tx, node.uid)?).collect();
                let changed = old_port != msg.port || old_nics != msg.nics;

                db::node::update(tx, node.uid, msg.port, machine_uuid)?;

                // If the updated node is a meta node, check if its corresponding target has a
                // registration token
                if msg.node_type == NodeType::Meta {
                    let stored_reg_token: Option<String> = tx.query_row(
                        sql!("SELECT reg_token FROM meta_targets WHERE node_id = ?1"),
                        [node.num_id()],
                        |row| row.get(0),
                    )?;

                    if let Some(ref t) = stored_reg_token
                        && t != &new_alias_or_reg_token
                    {
                        bail!(
                            "Meta node {node} has already been registered and its \
registration token ({new_alias_or_reg_token}) does not match the stored token ({t})",
                        );
                    } else if stored_reg_token.is_none() && !new_alias_or_reg_token.is_empty() {
                        tx.execute(
                            sql!(
                                "UPDATE targets SET reg_token = ?1
                                WHERE node_id = ?2 AND node_type = ?3"
                            ),
                            rusqlite::params![
                                new_alias_or_reg_token,
                                node.num_id(),
                                NodeType::Meta.sql_variant()
                            ],
                        )?;
                    }
                }

                (node, false, changed)
            } else {
                // New node, do additional checks and insert data

                // Check node registration is allowed. This should ignore registering client
                // nodes.
                if msg.node_type != NodeType::Client && registration_disable {
                    bail!("Registration of new nodes is not allowed");
                }

                let num_reg_clients: u32 = tx.query_row(
                    sql!("SELECT COUNT(DISTINCT node_uid) FROM nodes WHERE node_type = ?1"),
                    params![NodeType::Client.sql_variant()],
                    |row| row.get(0),
                )?;

                if msg.node_type == NodeType::Client
                    && let Some(cs) = licensed_clients
                    && num_reg_clients >= cs {
                        if reject {
                            bail!("Number of licensed clients ({MAX_NUM_CLIENTS}) exhausted. Client registration denied.");
                        } else {
                            log::warn!("Number of licensed clients ({MAX_NUM_CLIENTS}) exhausted but client doesn't support rejection.");
                        }
                    }

                let new_alias = if msg.node_type == NodeType::Client {
                    // In versions prior to 8.0 the string node ID generated by the client
                    // started with a number which is not allowed by the new alias schema.
                    // As part of BeeGFS 8 the nodeID generated for each client mount was
                    // updated to no longer start with a number, thus it is unlikely this
                    // would happen unless BeeGFS 8 was mounted by a BeeGFS 7 client.

                    let new_alias = Alias::try_from(new_alias_or_reg_token.clone()).ok();

                    if new_alias.is_none() {
                        log::warn!(
                            "Unable to use alias requested by client (possibly the\
client version < 8.0)"
                        );
                    }
                    new_alias
                } else {
                    None
                };

                // Insert new node entry
                let node = db::node::insert(tx, msg.node_id, new_alias, msg.node_type, msg.port)?;

                // if this is a meta node, auto-add a corresponding meta target after the node.
                if msg.node_type == NodeType::Meta {
                    // Either create a new TargetID/NodeID or use the given NodeID. In the latter
                    // case, convert it to a TargetID. Due to the difference in bitsize, meta node
                    // IDs are not allowed to be bigger than u16.
                    let target_id = match node.num_id() {
                        0 => db::misc::find_new_id(
                            tx,
                            "targets",
                            "target_id",
                            NodeType::Meta,
                            1..=0xFFFF,
                        )?,
                        n => TargetId::try_from(n).map_err(|_| anyhow!("{n} is not a valid numeric meta node id (must be between 1 and 65535)"))?,
                    };

                    // Do not set a registration token if the provided string is empty. This makes
                    // sure we don't set it to an empty string as provided by older meta nodes to
                    // prevent a mismatch after they are updated.
                    let tk = if !new_alias_or_reg_token.is_empty() {
                        Some(new_alias_or_reg_token.as_str())
                    } else {
                        None
                    };

                    db::target::insert(
                        tx,
                        target_id,
                        tk,
                        NodeTypeServer::Meta,
                        Some(target_id.into()),
                    )?;

                    // If this is the first meta target, set it as meta root
                    tx.execute(
                        sql!("INSERT OR IGNORE INTO root_inode (target_id) VALUES (?1)"),
                        [target_id],
                    )?;
                }

                (node, true, true)
            };

            // Update the corresponding nic lists
            if changed {
                db::node_nic::replace(
                    tx,
                    node.uid,
                    msg.nics.iter().map(|e| ReplaceNic {
                        nic_type: e.nic_type,
                        addr: &e.addr,
                        name: String::from_utf8_lossy(&e.name),
                    }),
                )?;
            }

            let meta_root = match node.node_type() {
                // In case this is a meta node, the requester expects info about the meta
                // root
                NodeType::Meta => db::misc::get_meta_root(tx)?,
                _ => MetaRoot::Unknown,
            };

            Ok((node, meta_root, is_new, changed))
        })
        .await?;

    app.replace_node_addrs(
        node.uid,
        nics.clone()
            .into_iter()
            .map(|e| SocketAddr::new(e.addr, msg.port))
            .collect::<Arc<_>>(),
    );

    if is_new {
        log::info!("Registered new node {node} (Requested Numeric Id: {requested_node_id})",);
    } else {
        log::debug!("Updated node {node} node",);
    }

    let node_num_id = node.num_id();

    // To avoid unnecessary network traffic and db load on get_nodes, we only notify about changes
    // if anything relevant actually changed.
    if !changed {
        return Ok(node_num_id);
    }

    // Don't wait for notifications to go out because server nodes only wait for a short time for
    // the reponse. On some systems broadcasting the notifications seems to take longer and
    // registration fails.
    let app = app.clone();
    tokio::spawn(async move {
        app.send_notifications(
            match node.node_type() {
                NodeType::Meta => &[NodeType::Meta, NodeType::Client],
                NodeType::Storage => &[NodeType::Meta, NodeType::Storage, NodeType::Client],
                NodeType::Client => &[NodeType::Meta],
                _ => &[],
            },
            &Heartbeat {
                instance_version: 0,
                nic_list_version: 0,
                node_type: node.node_type(),
                node_alias: String::from(node.alias).into_bytes(),
                ack_id: "".into(),
                node_num_id,
                root_num_id: match meta_root {
                    MetaRoot::Unknown => 0,
                    MetaRoot::Normal(node_id, _) => node_id,
                    MetaRoot::Mirrored(group_id) => group_id.into(),
                },
                is_root_mirrored: match meta_root {
                    MetaRoot::Unknown | MetaRoot::Normal(_, _) => 0,
                    MetaRoot::Mirrored(_) => 1,
                },
                port: msg.port,
                port_tcp_unused: msg.port,
                nic_list: nics,
                machine_uuid: vec![], // No need for the other nodes to know machine UUIDs
            },
        )
        .await;
    });

    Ok(node_num_id)
}
