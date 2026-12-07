use super::*;
use shared::bee_msg::misc::Ack;
use shared::bee_msg::node::*;

impl HandleWithResponse for Heartbeat {
    type Response = Ack;

    async fn handle(self, app: &impl App, req: &mut impl Request) -> Result<Self::Response> {
        fail_on_pre_shutdown(app)?;

        let ack = Ack {
            ack_id: self.ack_id,
        };

        if self.node_num_id == 0 {
            log::debug!(
                "Peer {:?} sent heartbeat for {:?} node without numeric id, ignoring it",
                req.addr(),
                self.node_type,
            );
            return Ok(ack);
        }

        let updated = app
            .write_tx_no_sync(move |tx| {
                let Some(node) =
                    try_resolve_num_id(tx, EntityType::Node, self.node_type, self.node_num_id)?
                else {
                    return Ok(false);
                };

                tx.execute_cached(
                    sql!("UPDATE nodes SET last_contact = DATETIME('now') WHERE node_uid = ?1"),
                    [node.uid],
                )?;

                Ok(true)
            })
            .await?;

        if !updated {
            log::debug!(
                "Peer {:?} sent heartbeat for unknown {:?} node {}, ignoring it",
                req.addr(),
                self.node_type,
                self.node_num_id
            );
        }

        Ok(ack)
    }
}
