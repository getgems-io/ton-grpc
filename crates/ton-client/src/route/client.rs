use crate::RequestHandler;
use crate::route::discover::first_block::FirstBlockDiscoverActorHandle;
use crate::route::discover::last_block::LastBlockDiscoverActorHandle;
use crate::route::registry::Registry;
use crate::route::{BlockCriteria, ChainId, Routed, Seqno};
use futures::future::{Ready, ready};
use std::convert::Infallible;
use std::sync::Arc;
use std::task::{Context, Poll};
use ton_tower::{Request, request::*};
use tower::Service;
use tower::load::Load;

#[derive(Clone)]
pub struct RoutedClient<S> {
    client: S,
    first_block_handle: FirstBlockDiscoverActorHandle,
    last_block_handle: LastBlockDiscoverActorHandle,
    registry: Arc<Registry>,
}

impl<S> Routed for RoutedClient<S> {
    fn route_changed(&self) -> Option<tokio::sync::futures::OwnedNotified> {
        Some(self.registry.changed())
    }

    fn contains(&self, chain: &ChainId, criteria: &BlockCriteria) -> bool {
        self.registry.contains(chain, criteria, false)
    }

    fn contains_not_available(&self, chain: &ChainId, criteria: &BlockCriteria) -> bool {
        self.registry.contains(chain, criteria, true)
    }

    fn last_seqno(&self) -> Option<Seqno> {
        let master_shard_id = self
            .last_block_handle
            .last_value()
            .as_ref()
            .map(|info| (info.last.workchain, info.last.shard))?;

        self.registry.get_last_seqno(&master_shard_id)
    }
}

impl<S> RoutedClient<S>
where
    S: RequestHandler<GetMasterchainInfo>
        + RequestHandler<Sync>
        + RequestHandler<LookUpBlockBySeqno>
        + RequestHandler<GetBlockHeader>
        + RequestHandler<GetShards>
        + Clone
        + Send
        + std::marker::Sync
        + 'static,
{
    pub fn new(id: String, client: S) -> Self {
        metrics::describe_counter!(
            "ton_liteserver_last_seqno",
            "The seqno of the latest block that is available for the liteserver to sync"
        );
        metrics::describe_counter!(
            "ton_liteserver_synced_seqno",
            "The seqno of the last block with which the liteserver is actually synchronized"
        );
        metrics::describe_counter!(
            "ton_liteserver_first_seqno",
            "The seqno of the first block that is available for the liteserver to request"
        );

        let registry = Arc::new(Registry::default());

        let last_block_handle =
            LastBlockDiscoverActorHandle::new(id.clone(), registry.clone(), client.clone());

        let first_block_handle = FirstBlockDiscoverActorHandle::new(
            id.clone(),
            registry.clone(),
            client.clone(),
            last_block_handle.clone(),
        );

        Self {
            client,
            first_block_handle,
            last_block_handle,
            registry,
        }
    }
}

impl<S> RoutedClient<S> {
    pub(crate) fn poll_initialized(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        self.first_block_handle.poll_initialized(cx)
    }
}

impl<S> Service<GetMasterchainInfo> for RoutedClient<S> {
    type Response = <GetMasterchainInfo as Request>::Response;
    type Error = Infallible;
    type Future = Ready<Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.poll_initialized(cx).map(Ok)
    }

    fn call(&mut self, _: GetMasterchainInfo) -> Self::Future {
        let response = self
            .last_block_handle
            .last_value()
            .as_ref()
            .expect("called before ready")
            .clone();

        ready(Ok(response))
    }
}

macro_rules! forward_service {
    ($($req:ty),* $(,)?) => {
        $(
            impl<S> Service<$req> for RoutedClient<S>
            where
                S: Service<$req>,
            {
                type Response = <S as Service<$req>>::Response;
                type Error = <S as Service<$req>>::Error;
                type Future = <S as Service<$req>>::Future;

                fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
                    std::task::ready!(self.poll_initialized(cx));
                    self.client.poll_ready(cx)
                }

                fn call(&mut self, req: $req) -> Self::Future {
                    self.client.call(req)
                }
            }
        )*
    };
}

forward_service!(
    Sync,
    LookUpBlockBySeqno,
    GetBlockHeader,
    GetShards,
    LookUpBlockByLt,
    GetTransactionIds,
    GetTransactions,
    SendMessage,
    SendMessageReturningHash,
    GetAccountState,
    GetAccountStateOnBlock,
    GetAccountStateByTransaction,
    GetAccountTransactions,
    GetShardAccountCell,
    GetShardAccountCellOnBlock,
    GetShardAccountCellByTransaction,
    RunGetMethod,
);

impl<S> Load for RoutedClient<S>
where
    S: Load,
{
    type Metric = S::Metric;

    fn load(&self) -> Self::Metric {
        self.client.load()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Router;
    use crate::pool::Balance;
    use crate::route::tests::header;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::task::{Wake, Waker};
    use ton_tower::response::MasterchainInfo;
    use tower::ServiceExt;

    #[tokio::test(start_paused = true)]
    async fn syncing_block_wakes_all_waiters_without_a_retry_or_a_self_wake() {
        let node = syncing_node().await;
        let pool = Balance::new(Router::new([node.clone()]));
        let request = || pool.clone().oneshot(GetBlockHeader { id: header(2).id });
        let mut first = std::pin::pin!(request());
        let mut second = std::pin::pin!(request());
        let flags = [Arc::new(WakeFlag::default()), Arc::new(WakeFlag::default())];
        let [one, two] = flags.clone().map(Waker::from);

        let pending = first.as_mut().poll(&mut Context::from_waker(&one));
        let also_pending = second.as_mut().poll(&mut Context::from_waker(&two));
        node.registry.upsert_left(&header(1));
        node.registry.upsert_right(&header(1));
        node.registry.upsert_right_end(&header(2).id);
        let self_woke = flags.iter().any(|flag| flag.0.load(Ordering::Relaxed));
        node.registry.upsert_right(&header(2));
        let notified = flags.iter().all(|flag| flag.0.load(Ordering::Relaxed));

        assert!(pending.is_pending() && also_pending.is_pending());
        assert!(!self_woke && notified);
        assert!(first.await.is_ok());
        assert!(second.await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn syncing_block_can_wait_until_the_overall_timeout() {
        let node = syncing_node().await;
        let pool = Balance::new(Router::new([node]));
        let limit = std::time::Duration::from_secs(5);
        let client = ton_tower::service::timeout::Timeout::new(pool, limit);
        let start = tokio::time::Instant::now();

        let result = client.oneshot(GetBlockHeader { id: header(2).id }).await;

        assert!(result.unwrap_err().is::<tower::timeout::error::Elapsed>());
        assert_eq!(start.elapsed(), limit);
    }

    #[tokio::test(start_paused = true)]
    async fn registry_update_before_first_poll_is_observed() {
        let node = syncing_node().await;
        let mut pool = Balance::new(Router::new([node.clone()]));
        let waiting = pool.call(GetBlockHeader { id: header(2).id });

        node.registry.upsert_right(&header(2));
        let result = futures::poll!(waiting);

        assert!(matches!(result, Poll::Ready(Ok(_))));
    }

    #[tokio::test(start_paused = true)]
    async fn clones_wait_for_the_first_block_without_self_waking() {
        let mut client = RoutedClient::new("test".into(), Stub::default());
        let mut other = client.clone();
        let wake = Arc::new(WakeFlag::default());
        let waker = Waker::from(wake.clone());
        let mut cx = Context::from_waker(&waker);

        let pending = Service::<GetMasterchainInfo>::poll_ready(&mut client, &mut cx);
        let self_woke = wake.0.load(Ordering::Relaxed);
        let ready = ServiceExt::<Sync>::ready(&mut other).await.is_ok();
        let notified = wake.0.load(Ordering::Relaxed);
        let info = client.oneshot(GetMasterchainInfo::default()).await.unwrap();

        assert!(pending.is_pending());
        assert!(!self_woke);
        assert!(ready && notified);
        assert_eq!(info.last, header(1).id);
    }

    #[rstest::rstest]
    #[case::last_block(1)]
    #[case::first_block(2)]
    #[tokio::test(start_paused = true)]
    async fn discovery_releases_capacity_and_recovers_after_readiness_failure(
        #[case] fail_lookup: usize,
    ) {
        let stub = Stub {
            fail_lookup: Some(fail_lookup),
            ..Default::default()
        };
        let failed = stub.failed.clone();
        let client = tower::limit::ConcurrencyLimit::new(stub, 1);
        let node = RoutedClient::new("test".into(), client.clone());
        let start = tokio::time::Instant::now();

        failed.notified().await;
        let capacity = futures::poll!(client.oneshot(Sync::default()));
        let info = node.oneshot(GetMasterchainInfo::default()).await.unwrap();

        assert!(matches!(capacity, Poll::Ready(Ok(_))));
        assert_eq!(info.last, header(1).id);
        assert!(start.elapsed() < crate::pool::DEFAULT_READY_TIMEOUT);
    }

    async fn syncing_node() -> RoutedClient<Stub> {
        let mut node = RoutedClient::new("test".into(), Stub::default());
        ServiceExt::<Sync>::ready(&mut node).await.unwrap();
        node.registry.upsert_left(&header(1));
        node.registry.upsert_right_end(&header(2).id);
        node
    }

    impl Load for Stub {
        type Metric = usize;

        fn load(&self) -> usize {
            0
        }
    }

    #[derive(Default)]
    struct WakeFlag(AtomicBool);

    impl Wake for WakeFlag {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    #[derive(Clone, Default)]
    struct Stub {
        lookups: Arc<AtomicUsize>,
        fail_lookup: Option<usize>,
        failed: Arc<tokio::sync::Notify>,
    }

    impl Service<LookUpBlockBySeqno> for Stub {
        type Response = <LookUpBlockBySeqno as Request>::Response;
        type Error = anyhow::Error;
        type Future = Ready<anyhow::Result<Self::Response>>;

        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<anyhow::Result<()>> {
            let lookup = self.lookups.fetch_add(1, Ordering::Relaxed) + 1;
            if self.fail_lookup == Some(lookup) {
                self.failed.notify_one();
                return Poll::Ready(Err(anyhow::anyhow!("temporary lookup failure")));
            }
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, _: LookUpBlockBySeqno) -> Self::Future {
            ready(Ok(header(1).id))
        }
    }

    macro_rules! respond {
        ($request:ty, $response:expr) => {
            impl Service<$request> for Stub {
                type Response = <$request as Request>::Response;
                type Error = anyhow::Error;
                type Future = Ready<anyhow::Result<Self::Response>>;

                fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<anyhow::Result<()>> {
                    Poll::Ready(Ok(()))
                }

                fn call(&mut self, _: $request) -> Self::Future {
                    ready(Ok($response))
                }
            }
        };
    }

    respond!(
        GetMasterchainInfo,
        MasterchainInfo {
            last: header(1).id,
            init: header(1).id,
            state_root_hash: String::new(),
        }
    );
    respond!(Sync, header(1).id);
    respond!(GetBlockHeader, header(1));
    respond!(GetShards, vec![]);
}
