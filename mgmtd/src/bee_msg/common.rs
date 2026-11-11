use super::*;
use rusqlite::Transaction;
use shared::bee_msg::target::*;
use shared::types::TargetId;
use std::time::Duration;

pub(super) fn get_targets_with_states(
    tx: &Transaction,
    pre_shutdown: bool,
    node_type: NodeTypeServer,
    node_offline_timeout: Duration,
) -> Result<Vec<(TargetId, TargetConsistencyState, TargetReachabilityState)>> {
    let targets = tx.query_map_collect(
        sql!(
            "SELECT t.target_id, t.consistency,
                (UNIXEPOCH('now') - UNIXEPOCH(t.last_update)), gp.p_target_id, gs.s_target_id
            FROM targets AS t
            INNER JOIN nodes AS n USING(node_type, node_id)
            LEFT JOIN buddy_groups AS gp ON gp.p_target_id = t.target_id AND gp.node_type = t.node_type
            LEFT JOIN buddy_groups AS gs ON gs.s_target_id = t.target_id AND gs.node_type = t.node_type
            WHERE t.node_type = ?1"
        ),
        [node_type.sql_variant()],
        |row| {
            let is_primary = row.get::<_, Option<TargetId>>(3)?.is_some();
            let is_secondary = row.get::<_, Option<TargetId>>(4)?.is_some();

            Ok((
                row.get(0)?,
                TargetConsistencyState::from_row(row, 1)?,
                if !pre_shutdown || is_secondary {
                    let age = Duration::from_secs(row.get(2)?);

                    // We never want to report a primary node of a buddy group as offline since this
                    // is considered invalid. Instead we just report ProbablyOffline and wait for the switchover.
                    if !is_primary && age > node_offline_timeout {
                        TargetReachabilityState::Offline
                    } else if age > node_offline_timeout / 2 {
                        TargetReachabilityState::ProbablyOffline
                    } else {
                        TargetReachabilityState::Online
                    }
                } else {
                    TargetReachabilityState::ProbablyOffline
                },
            ))
        },
    )?;

    Ok(targets)
}

/// Updates the `last_contact` time for all the nodes belonging to the passed targets and the
/// targets `last_update` times themselves.
///
/// # Return Value
/// Returns the number of targets (not nodes) that were not considered "online" before. Meaning they
/// were at least "probably offline".
pub(super) fn update_last_contact_times(
    tx: &Transaction,
    target_ids: &[TargetId],
    node_type: NodeTypeServer,
    offline_timeout: Duration,
) -> Result<usize> {
    let target_ids_param = sqlite::rarray_param(target_ids.iter().copied());

    tx.execute_cached(
        sql!(
            "UPDATE nodes AS n SET last_contact = DATETIME('now')
            WHERE n.node_uid IN (
            SELECT DISTINCT node_uid FROM targets_ext
            WHERE target_id IN rarray(?1) AND node_type = ?2)"
        ),
        rusqlite::params![&target_ids_param, node_type.sql_variant()],
    )?;

    let reachabilities_changed: usize = tx.query_row_cached(
        sql!(
            "SELECT COUNT(*) FROM targets
            WHERE target_id IN rarray(?1) AND node_type = ?2
                AND UNIXEPOCH(last_update) < UNIXEPOCH('now') - ?3"
        ),
        rusqlite::params![
            &target_ids_param,
            node_type.sql_variant(),
            offline_timeout.as_secs() / 2
        ],
        |row| row.get(0),
    )?;

    tx.execute_cached(
        sql!(
            "UPDATE targets SET last_update = DATETIME('now')
            WHERE target_id IN rarray(?1) AND node_type = ?2"
        ),
        rusqlite::params![&target_ids_param, node_type.sql_variant()],
    )?;

    Ok(reachabilities_changed)
}
