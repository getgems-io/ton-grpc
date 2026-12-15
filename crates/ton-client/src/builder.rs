use crate::{
    Client, RoutedClient, TonService,
    pool::{Balance, DiscoveredNodes, LiteServerDiscoverHandle},
};
use futures::{Stream, StreamExt, TryStreamExt, stream};
use std::{future::ready, path::PathBuf, time::Duration};
use tokio::time::{Interval, MissedTickBehavior};
use tokio_stream::wrappers::IntervalStream;
use ton_config::{TonConfig, default_ton_config_url, load_ton_config, read_ton_config};
use ton_tower::service::{
    connection::ConnectionManager,
    error::{ErrorLayer, ErrorService},
    metric::ConcurrencyMetric,
    retry::RetryPolicy,
    timeout::{Timeout, TimeoutLayer},
};
use tower::{
    Service, ServiceBuilder,
    discover::Change,
    limit::ConcurrencyLimit,
    retry::{Retry, RetryLayer, budget::TpsBudget},
    util::Either,
};
use url::Url;

type NodeService<S> =
    ConcurrencyMetric<ConcurrencyLimit<ErrorService<Timeout<ConnectionManager<S>>>>>;

type PoolNode<F> = RoutedClient<NodeService<<F as Service<TonConfig>>::Response>>;

type PoolBalance<F> = Balance<PoolNode<F>>;

pub type PoolTransport<F> =
    ErrorService<Timeout<Either<Retry<RetryPolicy, PoolBalance<F>>, PoolBalance<F>>>>;

fn node_service<S>(
    connection: ConnectionManager<S>,
    id: String,
    limit: usize,
    request_timeout: Duration,
) -> NodeService<S> {
    let timed = Timeout::new(connection, request_timeout);
    let limited = ConcurrencyLimit::new(ErrorService::new(timed), limit);
    ConcurrencyMetric::new(limited, id)
}

#[derive(Debug)]
pub enum ConfigSource {
    File { path: PathBuf },
    Url { url: Url, interval: Duration },
    Config { config: TonConfig },
}

pub struct TonClientBuilder<F> {
    factory: F,
    config_source: ConfigSource,
    timeout: Duration,
    ready_timeout: Duration,
    connect_timeout: Duration,
    request_timeout: Duration,
    ewma_default_rtt: Duration,
    ewma_decay: Duration,
    retry_enabled: bool,
    retry_budget_ttl: Duration,
    retry_min_per_sec: u32,
    retry_percent: f32,
    retry_first_delay: Duration,
    retry_max_delay: Duration,
}

impl<F: Default> Default for TonClientBuilder<F> {
    fn default() -> Self {
        Self::from_config_url(default_ton_config_url(), Duration::from_secs(60))
    }
}

impl<F: Default> TonClientBuilder<F> {
    pub fn from_config_path(path: PathBuf) -> Self {
        Self::with_factory_and_source(F::default(), ConfigSource::File { path })
    }

    pub fn from_config_url(url: Url, interval: Duration) -> Self {
        Self::with_factory_and_source(F::default(), ConfigSource::Url { url, interval })
    }

    pub fn from_config(config: &TonConfig) -> Self {
        Self::with_factory_and_source(
            F::default(),
            ConfigSource::Config {
                config: config.clone(),
            },
        )
    }

    pub fn from_config_source(config_source: impl Into<ConfigSource>) -> Self {
        Self::with_factory_and_source(F::default(), config_source.into())
    }
}

impl<F> TonClientBuilder<F> {
    pub fn with_factory_and_source(factory: F, config_source: ConfigSource) -> Self {
        Self {
            factory,
            config_source,
            timeout: Duration::from_secs(10),
            ready_timeout: crate::pool::DEFAULT_READY_TIMEOUT,
            connect_timeout: Duration::from_secs(5),
            request_timeout: Duration::from_secs(3),
            ewma_default_rtt: Duration::from_millis(70),
            ewma_decay: Duration::from_secs(10),
            retry_enabled: true,
            retry_budget_ttl: Duration::from_secs(10),
            retry_min_per_sec: 10,
            retry_percent: 0.1,
            retry_first_delay: Duration::from_millis(128),
            retry_max_delay: Duration::from_millis(4096),
        }
    }

    pub fn set_ewma_default_rtt(mut self, default_rtt: Duration) -> Self {
        self.ewma_default_rtt = default_rtt;
        self
    }

    pub fn set_ewma_decay(mut self, decay: Duration) -> Self {
        self.ewma_decay = decay;
        self
    }

    pub fn disable_retry(mut self) -> Self {
        self.retry_enabled = false;
        self
    }

    pub fn set_retry_budget_ttl(mut self, budget_ttl: Duration) -> Self {
        self.retry_budget_ttl = budget_ttl;
        self
    }

    pub fn set_retry_min_per_sec(mut self, retry_min_per_sec: u32) -> Self {
        self.retry_min_per_sec = retry_min_per_sec;
        self
    }

    pub fn set_retry_percent(mut self, retry_percent: f32) -> Self {
        self.retry_percent = retry_percent;
        self
    }

    pub fn set_retry_first_delay(mut self, first_delay: Duration) -> Self {
        self.retry_first_delay = first_delay;
        self
    }

    pub fn set_retry_max_delay(mut self, delay: Duration) -> Self {
        self.retry_max_delay = delay;
        self
    }

    /// Time to discover and initialize the first routable node (default 10s).
    pub fn set_ready_timeout(mut self, timeout: Duration) -> Self {
        self.ready_timeout = timeout;
        self
    }

    /// One factory call, excluding reconnect rate limiting (default 5s).
    pub fn set_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// One node call after dispatch, including discovery probes (default 3s).
    pub fn set_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    /// Overall call after initial readiness, including routing, queueing, retries
    /// and backoff (default 10s). The first node has a separate readiness limit.
    pub fn set_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn build(self) -> anyhow::Result<Client<PoolTransport<F>>>
    where
        F: Service<TonConfig, Response: TonService, Error: Send + Sync, Future: Send>
            + Clone
            + Send
            + 'static,
        anyhow::Error: From<F::Error>,
    {
        tracing::debug!(config_source = ?self.config_source);
        let lite_server_discover = match self.config_source {
            ConfigSource::File { path } => {
                let mut interval = tokio::time::interval(Duration::from_secs(1));
                interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
                LiteServerDiscoverHandle::new(read_ton_config_from_file_stream(path, interval))
            }
            ConfigSource::Url { url, interval } => {
                let mut interval = tokio::time::interval(interval);
                interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
                LiteServerDiscoverHandle::new(read_ton_config_from_url_stream(url, interval))
            }
            ConfigSource::Config { config } => {
                LiteServerDiscoverHandle::new(stream::once(ready(anyhow::Ok(config))))
            }
        };
        let factory = self.factory;
        let nodes = lite_server_discover.map_ok(move |change| match change {
            Change::Insert(id, config) => {
                let limited = ServiceBuilder::new()
                    .rate_limit(1, Duration::from_secs(60))
                    .map_future(move |future: F::Future| async move {
                        tokio::time::timeout(self.connect_timeout, future)
                            .await?
                            .map_err(anyhow::Error::from)
                    })
                    .service(factory.clone());
                let connection =
                    ConnectionManager::new(limited, config, self.ewma_default_rtt, self.ewma_decay);
                let service = node_service(
                    connection.clone(),
                    id.to_string(),
                    256,
                    self.request_timeout,
                );
                let node = RoutedClient::new(id.to_string(), service);

                Change::Insert(id, (node, connection))
            }
            Change::Remove(id) => Change::Remove(id),
        });

        let nodes = DiscoveredNodes::with_initializer(
            nodes,
            |(node, connection), cx| {
                let initialized = node.poll_initialized(cx);
                if initialized.is_pending()
                    && let Some(error) = connection.poll_connection_error(cx)
                {
                    return Err(std::sync::Arc::new(error));
                }
                Ok(initialized)
            },
            |(node, _)| node,
        );
        let svc = ServiceBuilder::new()
            .layer_fn(Client::new)
            .layer(ErrorLayer)
            .layer(TimeoutLayer::new(self.timeout))
            .option_layer(self.retry_enabled.then(|| {
                RetryLayer::new(RetryPolicy::new(
                    TpsBudget::new(
                        self.retry_budget_ttl,
                        self.retry_min_per_sec,
                        self.retry_percent,
                    ),
                    self.retry_first_delay.as_millis() as u64,
                    self.retry_max_delay,
                ))
            }))
            .service(
                Balance::from_nodes(nodes)
                    .with_connection_health()
                    .with_ready_timeout(self.ready_timeout),
            );

        Ok(svc)
    }
}

pub fn read_ton_config_from_file_stream(
    path: PathBuf,
    interval: Interval,
) -> impl Stream<Item = Result<TonConfig, anyhow::Error>> {
    IntervalStream::new(interval)
        .map(move |_| path.clone())
        .then(read_ton_config)
}

pub fn read_ton_config_from_url_stream(
    url: Url,
    interval: Interval,
) -> impl Stream<Item = Result<TonConfig, anyhow::Error>> {
    IntervalStream::new(interval)
        .map(move |_| url.clone())
        .then(load_ton_config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BlockCriteria, Routed, Router};
    use std::convert::Infallible;
    use tokio::sync::mpsc;
    use tokio_stream::wrappers::ReceiverStream;
    use ton_liteserver_client::adapter::LiteServerAdapter;
    use ton_tower::request::Sync;
    use tower::{ServiceExt, service_fn, util::BoxCloneSyncService};

    const FAST: Duration = Duration::from_millis(100);
    const SLOW: Duration = Duration::from_millis(250);

    #[tokio::test(start_paused = true)]
    async fn cloned_client_uses_the_configured_readiness_timeout() {
        let limit = Duration::from_secs(30);
        let client = stalled_client_builder()
            .set_connect_timeout(Duration::from_secs(60))
            .set_ready_timeout(limit)
            .set_timeout(FAST)
            .build()
            .unwrap();
        let start = tokio::time::Instant::now();

        let result = client.clone().wait_ready().await;

        assert!(result.is_err());
        assert_eq!(start.elapsed(), limit);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_connection_times_out_during_initial_readiness() {
        let mut client = stalled_client_builder()
            .set_connect_timeout(FAST)
            .build()
            .unwrap();
        let start = tokio::time::Instant::now();

        let error = client.wait_ready().await.unwrap_err();

        assert!(error.root_cause().is::<tokio::time::error::Elapsed>());
        assert_eq!(start.elapsed(), FAST);
    }

    #[tokio::test(start_paused = true)]
    async fn dispatched_request_times_out_after_three_seconds_by_default() {
        let service = service_fn(|_: Sync| std::future::pending());
        let factory = service_fn(move |()| ready(Ok::<_, Infallible>(Transport::new(service))));
        let node = test_node(factory, 1, "stalled".into());
        let start = tokio::time::Instant::now();

        let result = node.oneshot(Sync::default()).await;

        assert!(result.is_err());
        assert_eq!(start.elapsed(), Duration::from_secs(3));
    }

    #[tokio::test(start_paused = true)]
    async fn queue_time_and_retries_share_the_default_ten_second_timeout() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let attempts = Arc::new(AtomicUsize::default());
        let calls = attempts.clone();
        let service = Transport::new(service_fn(move |_: Sync| {
            calls.fetch_add(1, Ordering::Relaxed);
            std::future::pending()
        }));
        let factory = service_fn(move |()| ready(Ok::<_, Infallible>(service.clone())));
        let node = test_node(factory, 1, "stalled".into());
        let mut blocker = node.clone();
        blocker.ready().await.unwrap();
        let pool = Balance::new(Router::new([node]));
        let defaults = TonClientBuilder::<()>::default();
        let policy = RetryPolicy::new(
            TpsBudget::default(),
            defaults.retry_first_delay.as_millis() as u64,
            defaults.retry_max_delay,
        );
        let client = Timeout::new(Retry::new(policy, pool), defaults.timeout);
        let start = tokio::time::Instant::now();

        let (result, ()) = tokio::join!(biased; client.oneshot(Sync::default()), async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            drop(blocker);
        });

        assert!(result.unwrap_err().is::<tower::timeout::error::Elapsed>());
        assert_eq!(attempts.load(Ordering::Relaxed), 2);
        assert_eq!(start.elapsed(), Duration::from_secs(10));
    }

    #[tokio::test(start_paused = true)]
    async fn request_timeout_releases_capacity_and_does_not_include_queue_time() {
        let responses = std::sync::Arc::new(std::sync::Mutex::new([SLOW, FAST].into_iter()));
        let service = service_fn(move |_: Sync| {
            let latency = responses.lock().unwrap().next().unwrap();
            async move {
                tokio::time::sleep(latency).await;
                Ok::<_, Infallible>(latency)
            }
        });
        let transport = Transport::new(service);
        let factory = service_fn(move |()| ready(Ok::<_, Infallible>(transport.clone())));
        let connection = ConnectionManager::new(factory, (), FAST, SLOW);
        let node = node_service(connection, "test".into(), 1, Duration::from_millis(150));
        let pool = Balance::new(Router::new([node]));
        let start = tokio::time::Instant::now();

        let (first, second) = tokio::join!(biased; pool.clone().oneshot(Sync::default()), pool.oneshot(Sync::default()));

        assert!(first.is_err());
        assert_eq!(second.unwrap(), FAST);
        assert_eq!(start.elapsed(), SLOW);
    }

    #[tokio::test(start_paused = true)]
    async fn p2c_prefers_the_faster_node_for_sequential_requests() {
        let pool = warmed_pool().await;

        let mut fast_requests = 0;
        for _ in 0..32 {
            if pool.clone().oneshot(Sync::default()).await.unwrap() == FAST {
                fast_requests += 1;
            }
        }

        assert_eq!(fast_requests, 32);
    }

    #[tokio::test(start_paused = true)]
    async fn p2c_uses_the_slower_node_when_the_faster_node_is_busy() {
        let pool = warmed_pool().await;
        let request = || pool.clone().oneshot(Sync::default());

        let routes = tokio::try_join!(biased; request(), request(), request()).unwrap();

        assert_eq!(routes, (FAST, FAST, SLOW));
    }

    #[tokio::test(start_paused = true)]
    async fn saturated_pool_drains_the_queue_as_each_node_releases_capacity() {
        let pool = Balance::new(Router::new(warmed_nodes(1).await));
        let client = Timeout::new(pool, TonClientBuilder::<()>::default().timeout);
        let requests = (0..32)
            .map(|_| client.clone().oneshot(Sync::default()))
            .collect::<stream::FuturesUnordered<_>>();
        let start = tokio::time::Instant::now();

        let responses = requests.try_collect::<Vec<_>>().await.unwrap();

        assert_eq!(responses.len(), 32);
        assert!(responses.contains(&FAST) && responses.contains(&SLOW));
        assert!(start.elapsed() < FAST * 32);
    }

    #[tokio::test(start_paused = true)]
    async fn saturated_pool_expires_queued_requests_and_releases_capacity() {
        let pool = Balance::new(Router::new(warmed_nodes(1).await));
        let client = Timeout::new(pool, Duration::from_secs(2));
        let requests = (0..32)
            .map(|_| client.clone().oneshot(Sync::default()))
            .collect::<stream::FuturesUnordered<_>>();

        let results = requests.collect::<Vec<_>>().await;
        let recovered = client.oneshot(Sync::default()).await;

        assert!(results.iter().any(Result::is_ok));
        assert!(results.iter().any(Result::is_err));
        for error in results.into_iter().filter_map(Result::err) {
            assert!(error.is::<tower::timeout::error::Elapsed>());
        }
        assert!(recovered.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn clones_pick_up_node_changes_while_a_request_is_in_flight() {
        let [fast, slow] = warmed_nodes(1).await;
        let (tx, rx) = mpsc::channel(1);
        let discover = ReceiverStream::new(rx).take(3).map(Ok::<_, Infallible>);
        let mut pool = Balance::from_discovery(discover);
        let other = pool.clone();
        tx.send(Change::Insert(1, fast)).await.unwrap();
        ServiceExt::<Sync>::ready(&mut pool).await.unwrap();

        let inflight = pool.call(Sync::default());
        let routes = tokio::try_join!(
            biased;
            inflight,
            other.oneshot(Sync::default()),
            async {
                tx.send(Change::Insert(2, slow)).await.unwrap();
                tx.send(Change::Remove(1)).await.unwrap();
                tx.closed().await;
                pool.oneshot(Sync::default()).await
            }
        )
        .unwrap();

        assert_eq!(routes, (FAST, SLOW, SLOW));
    }

    #[tokio::test]
    async fn both_pool_clones_wake_when_one_node_reconnects() {
        let (connect, connecting) = tokio::sync::oneshot::channel();
        let mut connecting = Some(connecting);
        let factory = service_fn(move |()| connecting.take().unwrap());
        let node = test_node(factory, 256, "one".into());
        let (tx, rx) = mpsc::channel(1);
        let pool =
            Balance::from_discovery(ReceiverStream::new(rx).take(1).map(Ok::<_, Infallible>));
        tx.send(Change::Insert(1, node)).await.unwrap();
        tx.closed().await;
        let mut waiting = [pool.clone(), pool]
            .into_iter()
            .map(|pool| pool.oneshot(Sync::default()))
            .collect::<stream::FuturesUnordered<_>>();
        let pending = futures::poll!(waiting.next());

        let connected = connect.send(Transport::new(service_fn(|_: Sync| ready(Ok(FAST)))));
        let responses = waiting.map(Result::unwrap).collect::<Vec<_>>().await;

        assert!(pending.is_pending());
        assert!(connected.is_ok());
        assert_eq!(responses, [FAST, FAST]);
    }

    #[tokio::test(start_paused = true)]
    async fn rate_limited_reconnect_keeps_the_cause_through_pool_retries() {
        let factory = ServiceBuilder::new()
            .rate_limit(1, Duration::from_secs(60))
            .service(service_fn(|()| {
                ready(Err::<Transport, _>(std::io::Error::from(
                    std::io::ErrorKind::ConnectionRefused,
                )))
            }));
        let node = test_node(factory, 256, "failed".into());
        let pool = Balance::new(Router::new([node])).with_connection_health();
        let budget = TpsBudget::new(Duration::from_secs(10), 10, 0.1);
        let retry = Retry::new(RetryPolicy::new(budget, 1, Duration::from_secs(1)), pool);
        let client = ErrorService::new(Timeout::new(retry, Duration::from_secs(10)));

        let error = client.oneshot(Sync::default()).await.unwrap_err();

        assert!(error.root_cause().is::<std::io::Error>());
    }

    #[tokio::test(start_paused = true)]
    async fn p2c_finds_a_connected_peer_among_cached_failures() {
        let [_, slow] = warmed_nodes(256).await;
        let nodes = [failed_node().await, failed_node().await, slow];
        let pool = Balance::new(Router::new(nodes)).with_connection_health();

        let mut responses = Vec::new();
        for _ in 0..32 {
            responses.push(pool.clone().oneshot(Sync::default()).await.unwrap());
        }

        assert_eq!(responses, [SLOW; 32]);
    }

    #[tokio::test(start_paused = true)]
    async fn cached_failure_does_not_bypass_the_queue_for_a_busy_peer() {
        let [mut fast, _] = warmed_nodes(1).await;
        let pool =
            Balance::new(Router::new([failed_node().await, fast.clone()])).with_connection_health();
        fast.ready().await.unwrap();
        let mut request = std::pin::pin!(pool.oneshot(Sync::default()));

        let queued = futures::poll!(request.as_mut());
        drop(fast);

        assert!(queued.is_pending());
        assert_eq!(request.await.unwrap(), FAST);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_ready_reports_the_initial_connection_failure_to_all_clones() {
        let config = single_server_config();
        let factory = service_fn(|_: TonConfig| {
            ready(Err::<LiteServerAdapter, _>(std::io::Error::from(
                std::io::ErrorKind::ConnectionRefused,
            )))
        });
        let mut client =
            TonClientBuilder::with_factory_and_source(factory, ConfigSource::Config { config })
                .build()
                .unwrap();
        let mut other = client.clone();

        let (first, second) = tokio::join!(client.wait_ready(), other.wait_ready());

        for result in [first, second] {
            assert!(result.unwrap_err().root_cause().is::<std::io::Error>());
        }
    }

    fn stalled_client_builder() -> TonClientBuilder<
        impl Service<TonConfig, Response = LiteServerAdapter, Error = anyhow::Error, Future: Send>
        + Clone,
    > {
        let factory = service_fn(|_: TonConfig| std::future::pending());
        let config = single_server_config();
        TonClientBuilder::with_factory_and_source(factory, ConfigSource::Config { config })
    }

    fn single_server_config() -> TonConfig {
        use ton_config::{LiteServer, LiteServerId};

        let server = LiteServer::new(
            LiteServerId { key: "test".into() },
            "127.0.0.1:1".parse().unwrap(),
        );
        TonConfig::default().with_liteserver(server)
    }

    type Transport = BoxCloneSyncService<Sync, Duration, Infallible>;
    type Node = NodeService<Transport>;

    impl Routed for Node {
        fn contains(&self, _: &i32, _: &BlockCriteria) -> bool {
            true
        }

        fn contains_not_available(&self, _: &i32, _: &BlockCriteria) -> bool {
            false
        }

        fn last_seqno(&self) -> Option<i32> {
            Some(1)
        }
    }

    async fn failed_node() -> Node {
        let factory = ServiceBuilder::new()
            .rate_limit(1, Duration::from_secs(60))
            .service(service_fn(|()| {
                ready(Err::<Transport, _>(anyhow::anyhow!("offline")))
            }));
        let mut node = test_node(factory, 256, "failed".into());
        (&mut node).oneshot(Sync::default()).await.unwrap_err();
        node.ready().await.unwrap();
        node
    }

    async fn warmed_pool() -> Balance<Node> {
        Balance::new(Router::new(warmed_nodes(256).await))
    }

    async fn warmed_nodes(limit: usize) -> [Node; 2] {
        let mut nodes: [Node; 2] = [FAST, SLOW].map(|latency| {
            let service = service_fn(move |_: Sync| async move {
                tokio::time::sleep(latency).await;
                Ok(latency)
            });
            let factory = service_fn(move |()| ready(Ok::<_, Infallible>(Transport::new(service))));
            test_node(factory, limit, format!("{latency:?}"))
        });
        for node in &mut nodes {
            node.oneshot(Sync::default()).await.unwrap();
        }
        nodes
    }

    fn test_node<M>(factory: M, limit: usize, id: String) -> Node
    where
        M: Service<(), Response = Transport, Future: Send, Error: Send + Into<anyhow::Error>>
            + Send
            + 'static,
    {
        let defaults = TonClientBuilder::<()>::default();
        let connection =
            ConnectionManager::new(factory, (), defaults.ewma_default_rtt, defaults.ewma_decay);
        node_service(connection, id, limit, defaults.request_timeout)
    }
}
