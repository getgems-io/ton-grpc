use crate::route::BlockCriteria;
use crate::route::shard_bounds::ShardBounds;
use crate::route::shard_prefix::ShardPrefix;
use crate::route::{ChainId, Seqno, ShardId};
use dashmap::{DashMap, DashSet};
use std::sync::Arc;
use tokio::sync::Notify;
use ton_tower::response::{BlockHeader, BlockIdExt};

type ShardRegistry = DashMap<ChainId, DashSet<ShardId>>;
type ShardBoundsRegistry = DashMap<ShardId, ShardBounds>;

#[derive(Default)]
pub struct Registry {
    updates: Arc<Notify>,
    shard_registry: ShardRegistry,
    shard_bounds_registry: ShardBoundsRegistry,
}

impl Registry {
    pub fn changed(&self) -> tokio::sync::futures::OwnedNotified {
        self.updates.clone().notified_owned()
    }

    pub fn right_next(&self, shard_id: ShardId) -> Option<Seqno> {
        self.shard_bounds_registry
            .get(&shard_id)
            .and_then(|s| s.right_next_seqno())
    }

    pub fn get_last_seqno(&self, shard_id: &ShardId) -> Option<Seqno> {
        self.shard_bounds_registry
            .get(shard_id)
            .and_then(|s| s.right().map(|h| h.id.seqno))
    }

    pub fn upsert_left(&self, header: &BlockHeader) {
        let shard_id = (header.id.workchain, header.id.shard);

        self.update_shard_registry(&shard_id);

        tracing::trace!(
            chaid_id = header.id.workchain,
            shard_id = header.id.shard,
            seqno = header.id.seqno,
            "left block"
        );

        let previous = self
            .shard_bounds_registry
            .entry(shard_id)
            .or_default()
            .left_replace(header.clone());
        if previous.as_ref() != Some(header) {
            self.updates.notify_waiters();
        }
    }

    pub fn upsert_right(&self, header: &BlockHeader) {
        let shard_id = (header.id.workchain, header.id.shard);

        self.update_shard_registry(&shard_id);

        tracing::trace!(
            chaid_id = header.id.workchain,
            shard_id = header.id.shard,
            seqno = header.id.seqno,
            "right block"
        );

        let previous = self
            .shard_bounds_registry
            .entry(shard_id)
            .or_default()
            .right_replace(header.clone());
        if previous.as_ref() != Some(header) {
            self.updates.notify_waiters();
        }
    }

    pub fn upsert_right_end(&self, block_id: &BlockIdExt) {
        let shard_id = (block_id.workchain, block_id.shard);

        self.update_shard_registry(&shard_id);

        tracing::trace!(
            chaid_id = block_id.workchain,
            shard_id = block_id.shard,
            seqno = block_id.seqno,
            "right end block"
        );

        let previous = self
            .shard_bounds_registry
            .entry(shard_id)
            .or_default()
            .right_seqno_replace(block_id.seqno);
        if previous != Some(block_id.seqno) {
            self.updates.notify_waiters();
        }
    }

    pub fn update_shard_registry(&self, shard_id: &ShardId) {
        let entry = self.shard_registry.entry(shard_id.0).or_default();

        if entry.contains(shard_id) {
            return;
        }

        tracing::trace!(chaid_id = shard_id.0, shard_id = shard_id.1, "new shard");

        entry.insert(*shard_id);
    }

    pub fn contains(&self, chain: &ChainId, criteria: &BlockCriteria, not_available: bool) -> bool {
        match criteria {
            BlockCriteria::LogicalTime { address, lt } => self
                .shard_registry
                .get(chain)
                .map(|shard_ids| {
                    shard_ids
                        .iter()
                        .filter_map(|shard_id| {
                            ShardPrefix::from_shard_id(shard_id.1 as u64)
                                .matches(address)
                                .then(|| self.shard_bounds_registry.get(&shard_id))
                                .flatten()
                        })
                        .any(|bounds| bounds.contains_lt(*lt, not_available))
                })
                .unwrap_or(false),
            BlockCriteria::Seqno { shard, seqno } => {
                let shard_id = (*chain, *shard);
                let Some(bounds) = self.shard_bounds_registry.get(&shard_id) else {
                    return false;
                };

                bounds.contains_seqno(*seqno, not_available)
            }
        }
    }
}
