use crate::RequestHandler;
use crate::algo::binary_search::{BinarySearch, BlockAvailability};
use crate::route::discover::last_block::LastBlockDiscoverActorHandle;
use crate::route::registry::Registry;
use futures::FutureExt;
use futures::channel::oneshot;
use futures::future::Shared;
use futures::never::Never;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::time::{MissedTickBehavior, interval};
use ton_tower::actor::{AbortOnDropHandle, Actor};
use ton_tower::request::{GetBlockHeader, GetMasterchainInfo, GetShards, LookUpBlockBySeqno};
use ton_tower::response::{BlockHeader, BlockIdExt};
use tower::ServiceExt;

#[derive(Clone)]
pub struct FirstBlockDiscoverActorHandle {
    initialized: Option<Shared<oneshot::Receiver<()>>>,
    _handle: Arc<AbortOnDropHandle<Never>>,
}

impl FirstBlockDiscoverActorHandle {
    pub fn new<S>(
        id: String,
        registry: Arc<Registry>,
        client: S,
        rx: LastBlockDiscoverActorHandle,
    ) -> Self
    where
        S: RequestHandler<GetMasterchainInfo>
            + RequestHandler<GetShards>
            + RequestHandler<LookUpBlockBySeqno>
            + RequestHandler<GetBlockHeader>
            + Clone
            + Send
            + 'static,
    {
        let (tx, rx_ready) = oneshot::channel();
        let handle = FirstBlockDiscover {
            id,
            registry,
            client,
            rx,
            current: None,
            initialized: Some(tx),
        }
        .spawn_cancellable();

        Self {
            initialized: Some(rx_ready.shared()),
            _handle: Arc::new(handle),
        }
    }

    pub fn poll_initialized(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        if let Some(ready) = &mut self.initialized {
            std::task::ready!(ready.poll_unpin(cx)).expect("first block actor stopped");
            self.initialized = None;
        }
        Poll::Ready(())
    }
}

struct FirstBlockDiscover<S> {
    id: String,
    client: S,
    registry: Arc<Registry>,
    rx: LastBlockDiscoverActorHandle,
    current: Option<BlockHeader>,
    initialized: Option<oneshot::Sender<()>>,
}

impl<S> Actor for FirstBlockDiscover<S>
where
    S: RequestHandler<GetMasterchainInfo>
        + RequestHandler<GetShards>
        + RequestHandler<LookUpBlockBySeqno>
        + RequestHandler<GetBlockHeader>
        + Clone
        + Send
        + 'static,
{
    type Output = Never;

    async fn run(mut self) -> Self::Output {
        self.rx
            .changed()
            .await
            .expect("failed to wait for last block");

        let mut timer = interval(Duration::from_secs(30));
        timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut retry_delay = Duration::from_millis(250);

        loop {
            timer.tick().await;

            let Some(start) = self.rx.last_value().as_ref().map(|m| m.last.clone()) else {
                continue;
            };

            if let Ok(Some(mfb)) = self.next(start).await {
                self.current.replace(mfb);
                if let Some(tx) = self.initialized.take() {
                    let _ = tx.send(());
                }
            } else if self.current.is_none() {
                // The normal refresh period exceeds the startup deadline.
                timer.reset_after(retry_delay);
                retry_delay = (retry_delay * 2).min(Duration::from_secs(4));
            }
        }
    }
}

impl<S> FirstBlockDiscover<S>
where
    S: RequestHandler<GetMasterchainInfo>
        + RequestHandler<GetShards>
        + RequestHandler<LookUpBlockBySeqno>
        + RequestHandler<GetBlockHeader>
        + Clone
        + Send
        + 'static,
{
    async fn next(&mut self, start: BlockIdExt) -> anyhow::Result<Option<BlockHeader>> {
        if let Some(ref mfb) = self.current {
            let probe = self
                .client
                .clone()
                .oneshot(GetShards {
                    block_id: mfb.id.clone(),
                })
                .await;
            if let Err(e) = probe {
                tracing::trace!(seqno = mfb.id.seqno, e = ?e, "first block not available anymore");
            } else {
                tracing::trace!("first block still available");

                return Ok(None);
            }
        }

        let lhs = self.current.as_ref().map(|n| n.id.seqno);
        let cur = self.current.as_ref().map(|n| n.id.seqno + 32);
        let headers = BlockAvailability::new(&mut self.client)
            .starting_at(cur.unwrap_or(start.seqno - 200000))
            .with_tolerance(4)
            .from(lhs)
            .to(Some(start.into()))
            .find()
            .await?;

        for header in &headers {
            self.registry.upsert_left(header);
        }

        let Some(mfb) = headers.into_iter().next() else {
            return Ok(None);
        };

        metrics::counter!("ton_liteserver_first_seqno", "liteserver_id" => self.id.clone())
            .absolute(mfb.id.seqno as u64);

        Ok(Some(mfb))
    }
}
