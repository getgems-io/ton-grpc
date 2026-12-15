use crate::RequestHandler;
use crate::algo::binary_search::BinarySearch;
use futures::{TryFutureExt, TryStreamExt};
use std::iter::once;
use ton_tower::request::{GetBlockHeader, GetMasterchainInfo, GetShards, LookUpBlockBySeqno};
use ton_tower::response::{BlockHeader, BlockId};
use tower::ServiceExt;

pub struct BlockAvailability<'a, S> {
    client: &'a mut S,
}

impl<'a, S> BlockAvailability<'a, S> {
    pub fn new(client: &'a mut S) -> Self {
        Self { client }
    }
}

impl<S> BinarySearch for BlockAvailability<'_, S>
where
    S: RequestHandler<GetMasterchainInfo>
        + RequestHandler<GetShards>
        + RequestHandler<LookUpBlockBySeqno>
        + RequestHandler<GetBlockHeader>
        + Clone
        + Send
        + 'static,
{
    type Item = Vec<BlockHeader>;

    async fn probe(&mut self, point: BlockId) -> anyhow::Result<Self::Item> {
        // A failed readiness check invalidates the handle for this probe.
        let mut client = self.client.clone();
        let block_id = (&mut client)
            .oneshot(LookUpBlockBySeqno {
                chain: point.workchain,
                shard: point.shard,
                seqno: point.seqno,
            })
            .await?;

        let shards = (&mut client)
            .oneshot(GetShards {
                block_id: block_id.clone(),
            })
            .await?;

        let requests = once(block_id).chain(shards).map(|id| GetBlockHeader { id });

        client
            .call_all(futures::stream::iter(requests))
            .try_collect()
            .await
    }

    async fn upper_bound(&mut self) -> anyhow::Result<BlockId> {
        self.client
            .clone()
            .oneshot(GetMasterchainInfo::default())
            .map_ok(|r| r.last.into())
            .await
    }
}
