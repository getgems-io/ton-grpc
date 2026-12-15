use super::discover::{DiscoveredNodes, Nodes};
use crate::route::{Candidates, Error, Routed, Router, ToRoute};
use futures::future::{BoxFuture, select_all};
use std::future::{pending, poll_fn};
use std::hash::Hash;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::sync::futures::OwnedNotified;
use tokio::time::{Sleep, sleep};
use ton_tower::IntoRequest;
use tower::discover::Discover;
use tower::load::Load;
use tower::timeout::error::Elapsed;
use tower::{BoxError, Service};

pub(crate) const DEFAULT_READY_TIMEOUT: Duration = Duration::from_secs(10);

/// With discovery, readiness waits for the first nonempty pool (default 10s).
/// The caller's timeout covers routing and waiting for capacity after readiness.
pub struct Balance<S: Load> {
    router: Router<S>,
    is_failed: fn(&S::Metric) -> bool,
    ready_timeout: Duration,
    waiting: Option<Pin<Box<Sleep>>>,
}

impl<S: Clone + Load> Clone for Balance<S> {
    fn clone(&self) -> Self {
        Self {
            router: self.router.clone(),
            is_failed: self.is_failed,
            ready_timeout: self.ready_timeout,
            waiting: None,
        }
    }
}

impl<S: Load> Balance<S> {
    pub fn new(router: Router<S>) -> Self {
        metrics::describe_counter!("ton_router_miss_count", "Count of misses in router");
        metrics::describe_counter!(
            "ton_router_delayed_count",
            "Count of delayed requests in router"
        );
        Self {
            router,
            is_failed: |_| false,
            ready_timeout: DEFAULT_READY_TIMEOUT,
            waiting: None,
        }
    }

    pub(crate) fn from_nodes(nodes: DiscoveredNodes<S>) -> Self {
        Self::new(Router {
            nodes: Nodes::Live(nodes),
        })
    }

    pub(crate) fn with_ready_timeout(mut self, timeout: Duration) -> Self {
        self.ready_timeout = timeout;
        self
    }

    pub(crate) fn with_connection_health<M>(mut self) -> Self
    where
        S: Load<Metric = (bool, M)>,
    {
        self.is_failed = |(failed, _)| *failed;
        self
    }
}

impl<S: Clone + Load + Send + Sync + 'static> Balance<S> {
    /// Follows a stream of nodes that already have routing data.
    pub fn from_discovery<D>(discover: D) -> Self
    where
        D: Discover<Service = S, Error: Into<BoxError>, Key: Hash + Send> + Send + 'static,
    {
        Self::from_nodes(DiscoveredNodes::new(discover))
    }
}

impl<S, R> Service<R> for Balance<S>
where
    R: ToRoute + IntoRequest<Request: Send + 'static>,
    S: Service<R::Request, Error: Into<BoxError>, Future: Send>
        + Routed
        + Clone
        + Load
        + Send
        + Sync
        + 'static,
{
    type Response = S::Response;
    type Error = BoxError;
    type Future = BoxFuture<'static, Result<Self::Response, BoxError>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        match self.router.nodes.poll_ready(cx) {
            Poll::Pending => {
                let timer = self
                    .waiting
                    .get_or_insert_with(|| Box::pin(sleep(self.ready_timeout)));
                std::task::ready!(timer.as_mut().poll(cx));
                self.waiting = None;
                Poll::Ready(Err(Elapsed::new().into()))
            }
            Poll::Ready(result) => {
                self.waiting = None;
                Poll::Ready(result)
            }
        }
    }

    fn call(&mut self, req: R) -> Self::Future {
        let route = req.to_route();
        let request = req.into_request();
        let mut router = self.router.clone();
        let initial = router.candidates(route);
        let is_failed = self.is_failed;

        Box::pin(async move {
            let mut selected = initial;
            let mut changes = Vec::<Pin<Box<OwnedNotified>>>::new();
            let mut subscribed = false;
            let response = loop {
                let candidates = match selected {
                    Ok(Some(candidates)) => Some(candidates),
                    Ok(None) => {
                        router.nodes.changed().await.ok_or(Error::RouteUnknown)?;
                        selected = router.candidates(route);
                        subscribed = false;
                        changes.clear();
                        continue;
                    }
                    Err(Error::RouteNotAvailable) if !subscribed || !changes.is_empty() => None,
                    Err(error) => return Err(BoxError::from(error)),
                };

                tokio::select! {
                    biased;
                    Some(()) = router.nodes.changed() => {}
                    _ = async { select_all(&mut changes).await }, if !changes.is_empty() => {}
                    ready = pick_ready(candidates, is_failed) => break ready?.call(request),
                    // On the fast path no subscriptions or extra snapshots are needed.
                    _ = std::future::ready(()), if !subscribed => {}
                }

                // Subscribe before reading the ranges again, including when a
                // request first encounters backpressure.
                changes.clear();
                if let Some(nodes) = router.nodes.snapshot()? {
                    changes.extend(nodes.iter().filter_map(Routed::route_changed).map(Box::pin));
                }
                subscribed = true;
                selected = router.candidates(route);
            };
            drop(changes);
            drop(router);
            response.await.map_err(Into::into)
        })
    }
}

async fn pick_ready<S, R>(
    candidates: Option<Candidates<S>>,
    is_failed: fn(&S::Metric) -> bool,
) -> Result<S, BoxError>
where
    S: Service<R> + Load + Clone,
{
    let Some(mut candidates) = candidates else {
        // Wait for a registry or discovery change while a known block syncs.
        return pending().await;
    };
    let mut waiting = Vec::new();
    poll_fn(|cx| {
        let mut first = None;
        let mut failed = None;
        // The first two ready nodes in a random permutation are a uniform
        // P2C sample. Keep pending handles across wakes to retain their permits.
        let mut remaining = waiting.len();
        loop {
            let mut node = if remaining > 0 {
                remaining -= 1;
                waiting.swap_remove(remaining)
            } else if let Some(node) = candidates.draw() {
                node
            } else {
                break;
            };
            match node.poll_ready(cx) {
                Poll::Pending => waiting.push(node),
                Poll::Ready(Err(_)) => continue,
                Poll::Ready(Ok(())) => {
                    let load = node.load();
                    // A failed connection can only return its cause. Keep one
                    // for the all-failed case without spending a P2C slot.
                    if is_failed(&load) {
                        failed.get_or_insert(node);
                        continue;
                    }
                    if let Some((other, cost)) = first {
                        return Poll::Ready(Ok(if cost <= load { other } else { node }));
                    }
                    first = Some((node, load));
                }
            }
        }
        match first {
            Some((node, _)) => Poll::Ready(Ok(node)),
            None if waiting.is_empty() => {
                Poll::Ready(failed.ok_or_else(|| Error::RouteNotAvailable.into()))
            }
            None => Poll::Pending,
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route::BlockCriteria;
    use futures::{StreamExt, stream};
    use mockall::mock;
    use rstest::rstest;
    use std::future::{Ready, ready};
    use std::time::Duration;
    use tokio::sync::{mpsc, watch};
    use tokio_stream::wrappers::ReceiverStream;
    use ton_tower::request::GetMasterchainInfo;
    use ton_tower::service::retry::RetryPolicy;
    use ton_tower::service::timeout::Timeout;
    use tower::ServiceExt;
    use tower::discover::{Change, ServiceList};
    use tower::retry::{Retry, budget::TpsBudget};

    #[tokio::test]
    async fn p2c_only_clones_and_reserves_two_distinct_ready_nodes() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cloned = Arc::new(AtomicUsize::new(0));
        let polled = Arc::new(AtomicUsize::new(0));
        let nodes: Vec<_> = (0_usize..8)
            .map(|id| {
                let cloned = cloned.clone();
                let polled = polled.clone();
                let mut node = MockNode::new();
                node.expect_last_seqno().return_const(Some(20));
                node.expect_clone().returning(move || {
                    cloned.fetch_add(1, Ordering::Relaxed);
                    let mut service = MockNode::new();
                    let polled = polled.clone();
                    service.expect_poll_ready().returning(move |_| {
                        polled.fetch_or(1 << id, Ordering::Relaxed);
                        Poll::Ready(Ok(()))
                    });
                    service.expect_load().return_const(id);
                    service.expect_call().returning(|_| ready(Ok("ok")));
                    service
                });
                node
            })
            .collect();
        let pool = Balance::new(Router::new(nodes));

        let response = pool.oneshot(GetMasterchainInfo::default()).await;

        assert_eq!(response.unwrap(), "ok");
        assert_eq!(polled.load(Ordering::Relaxed).count_ones(), 2);
        assert_eq!(cloned.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn p2c_finds_a_lone_ready_node_among_pending_and_failed_peers() {
        let (_, seqno) = watch::channel(20);
        let pool = Balance::new(Router::new([
            busy_node(),
            failing_node(),
            busy_node(),
            ready_node("healthy", seqno),
        ]));

        let result = pool.oneshot(GetMasterchainInfo::default()).await;

        assert_eq!(result.unwrap(), "healthy");
    }

    #[tokio::test(start_paused = true)]
    async fn overall_timeout_starts_after_initial_readiness_and_survives_updates() {
        let (tx, rx) = mpsc::channel(1);
        let pool = Balance::from_discovery(ReceiverStream::new(rx).map(Ok::<_, BoxError>));
        let policy = RetryPolicy::new(TpsBudget::default(), 1, Duration::from_secs(1));
        let mut client = Timeout::new(Retry::new(policy, pool), Duration::from_secs(3));
        let start = tokio::time::Instant::now();

        let (result, ()) = tokio::join!(
            (&mut client).oneshot(GetMasterchainInfo::default()),
            async {
                tokio::time::sleep(Duration::from_secs(8)).await;
                tx.send(Change::Insert(1, busy_node())).await.unwrap();
                tokio::time::sleep(Duration::from_secs(1)).await;
                tx.send(Change::Insert(1, busy_node())).await.unwrap();
            }
        );
        let elapsed = start.elapsed();
        let (_, seqno) = watch::channel(21);
        tx.send(Change::Insert(1, ready_node("recovered", seqno)))
            .await
            .unwrap();
        let response = (&mut client).oneshot(GetMasterchainInfo::default()).await;

        assert!(result.unwrap_err().is::<Elapsed>());
        assert_eq!(elapsed, Duration::from_secs(11));
        assert_eq!(response.unwrap(), "recovered");
    }

    #[tokio::test(start_paused = true)]
    async fn initial_readiness_has_its_own_ten_second_deadline() {
        let discover = stream::pending::<Result<Change<i32, MockNode>, BoxError>>();
        let pool = Balance::from_discovery(discover);
        let start = tokio::time::Instant::now();

        let result = pool.oneshot(GetMasterchainInfo::default()).await;

        assert!(result.unwrap_err().is::<Elapsed>());
        assert_eq!(start.elapsed(), Duration::from_secs(10));
    }

    #[tokio::test(start_paused = true)]
    async fn losing_the_last_node_does_not_restart_initial_readiness_for_clones() {
        let (tx, rx) = mpsc::channel(1);
        let pool = Balance::from_discovery(ReceiverStream::new(rx).map(Ok::<_, BoxError>));
        let mut first = pool.clone();
        tx.send(Change::Insert(1, busy_node())).await.unwrap();
        ServiceExt::<GetMasterchainInfo>::ready(&mut first)
            .await
            .unwrap();
        tx.send(Change::Remove(1)).await.unwrap();
        let _permit = tx.reserve().await.unwrap();
        let client = Timeout::new(pool, Duration::from_secs(4));
        let start = tokio::time::Instant::now();

        let result = client.oneshot(GetMasterchainInfo::default()).await;

        assert!(result.unwrap_err().is::<Elapsed>());
        assert_eq!(start.elapsed(), Duration::from_secs(4));
    }

    #[tokio::test]
    async fn readiness_does_not_depend_on_request_capacity() {
        let (tx, rx) = mpsc::channel(1);
        let mut pool =
            Balance::from_discovery(ReceiverStream::new(rx).take(1).map(Ok::<_, BoxError>));
        tx.send(Change::Insert(1, busy_node())).await.unwrap();
        tx.closed().await;

        let result = futures::poll!(ServiceExt::<GetMasterchainInfo>::ready(&mut pool));

        assert!(matches!(result, Poll::Ready(Ok(_))));
    }

    #[tokio::test]
    async fn waiting_request_uses_replacement_even_if_old_node_never_wakes() {
        let (tx, rx) = mpsc::channel(2);
        let mut pool =
            Balance::from_discovery(ReceiverStream::new(rx).take(2).map(Ok::<_, BoxError>));
        tx.send(Change::Insert(1, busy_node())).await.unwrap();
        ServiceExt::<GetMasterchainInfo>::ready(&mut pool)
            .await
            .unwrap();
        let mut waiting = stream::FuturesUnordered::new();
        waiting.push(pool.call(GetMasterchainInfo::default()));
        let before = futures::poll!(waiting.next());

        let (_, seqno) = watch::channel(20);
        tx.send(Change::Insert(1, ready_node("new", seqno)))
            .await
            .unwrap();
        tx.closed().await;
        let after = futures::poll!(waiting.next());

        assert!(before.is_pending());
        assert!(matches!(after, Poll::Ready(Some(Ok("new")))));
    }

    #[tokio::test(start_paused = true)]
    async fn retry_recomputes_candidates_after_a_failed_call() {
        let (advance, seqno) = watch::channel(19);
        let pool = Balance::from_discovery(ServiceList::new([
            fail_and_advance(advance),
            ready_node("new", seqno),
        ]));
        let policy = RetryPolicy::new(TpsBudget::default(), 1, Duration::from_secs(1));

        let result = Retry::new(policy, pool)
            .oneshot(GetMasterchainInfo::default())
            .await;

        assert_eq!(result.unwrap(), "new");
    }

    #[rstest]
    #[case::before_call(true)]
    #[case::after_call_before_first_poll(false)]
    #[tokio::test]
    async fn request_survives_an_empty_pool_between_updates(#[case] remove_before_call: bool) {
        let (tx, rx) = mpsc::channel(1);
        let mut pool = Balance::from_discovery(ReceiverStream::new(rx).map(Ok::<_, BoxError>));
        tx.send(Change::Insert(1, busy_node())).await.unwrap();
        ServiceExt::<GetMasterchainInfo>::ready(&mut pool)
            .await
            .unwrap();
        let waiting = (!remove_before_call).then(|| pool.call(GetMasterchainInfo::default()));

        tx.send(Change::Remove(1)).await.unwrap();
        let permit = tx.reserve().await.unwrap();
        let mut request = waiting.unwrap_or_else(|| pool.call(GetMasterchainInfo::default()));
        let empty = futures::poll!(&mut request);
        let (_, seqno) = watch::channel(21);
        permit.send(Change::Insert(2, ready_node("new", seqno)));
        let result = request.await.unwrap();

        assert!(empty.is_pending());
        assert_eq!(result, "new");
    }

    #[tokio::test]
    async fn closed_discovery_with_no_nodes_reports_unknown_route() {
        let discover = stream::empty::<Result<Change<i32, MockNode>, BoxError>>();
        let mut pool = Balance::from_discovery(discover);

        let result = ServiceExt::<GetMasterchainInfo>::ready(&mut pool).await;

        assert!(matches!(
            result.err().unwrap().downcast_ref(),
            Some(Error::RouteUnknown)
        ));
    }

    #[tokio::test]
    async fn each_call_uses_the_latest_node_at_dispatch() {
        let (_, first) = watch::channel(20);
        let (advance, second) = watch::channel(19);
        let mut pool = Balance::new(Router::new([
            ready_node("first", first),
            ready_node("second", second),
        ]));
        ServiceExt::<GetMasterchainInfo>::ready(&mut pool)
            .await
            .unwrap();

        let earlier = pool.call(GetMasterchainInfo::default());
        advance.send(21).unwrap();
        let later = pool.oneshot(GetMasterchainInfo::default()).await.unwrap();
        let earlier = earlier.await.unwrap();

        assert_eq!(earlier, "first");
        assert_eq!(later, "second");
    }

    #[tokio::test]
    async fn discovery_error_reaches_all_pool_clones() {
        let discover = stream::iter(vec![Err::<Change<i32, MockNode>, BoxError>(
            "discover failed".into(),
        )]);
        let mut pool = Balance::from_discovery(discover);
        let mut other = pool.clone();

        let (first, second) = tokio::join!(
            ServiceExt::<GetMasterchainInfo>::ready(&mut pool),
            ServiceExt::<GetMasterchainInfo>::ready(&mut other),
        );

        assert_eq!(first.err().unwrap().to_string(), "discover failed");
        assert_eq!(second.err().unwrap().to_string(), "discover failed");
    }

    #[tokio::test]
    async fn returns_pending_when_no_services_and_discover_still_active() {
        let discover = stream::pending::<Result<Change<i32, MockNode>, BoxError>>();
        let mut pool = Balance::from_discovery(discover);

        let result = futures::poll!(ServiceExt::<GetMasterchainInfo>::ready(&mut pool));

        assert!(result.is_pending());
    }

    #[tokio::test]
    async fn discovery_runs_until_the_last_pool_is_dropped() {
        let (tx, rx) = mpsc::channel::<Result<Change<i32, MockNode>, BoxError>>(1);
        let pool = Balance::from_discovery(ReceiverStream::new(rx));
        let other = pool.clone();
        tx.send(Ok(Change::Remove(1))).await.unwrap();

        drop(pool);
        let active = tx.send(Ok(Change::Remove(2))).await;
        drop(other);
        tx.closed().await;

        assert!(active.is_ok());
    }

    #[tokio::test]
    async fn exhausted_candidates_immediately_return_route_not_available() {
        let pool = Balance::new(Router::new([failing_node(), failing_node()]));

        let result = futures::poll!(pool.oneshot(GetMasterchainInfo::default()));

        let Poll::Ready(Err(error)) = result else {
            panic!("expected an immediate routing error");
        };
        assert!(matches!(
            error.downcast_ref(),
            Some(Error::RouteNotAvailable)
        ));
    }

    #[tokio::test]
    async fn readiness_failure_does_not_hide_a_healthy_peer() {
        let (_, seqno) = watch::channel(20);
        let pool = Balance::new(Router::new([failing_node(), ready_node("healthy", seqno)]));

        let result = pool.oneshot(GetMasterchainInfo::default()).await;

        assert_eq!(result.unwrap(), "healthy");
    }

    mock! {
        Node {}

        impl Clone for Node {
            fn clone(&self) -> Self;
        }

        impl Service<GetMasterchainInfo> for Node {
            type Response = &'static str;
            type Error = BoxError;
            type Future = Ready<Result<&'static str, BoxError>>;

            fn poll_ready<'a>(&mut self, _cx: &mut Context<'a>) -> Poll<Result<(), BoxError>>;
            fn call(&mut self, _req: GetMasterchainInfo) -> Ready<Result<&'static str, BoxError>>;
        }

        impl Load for Node {
            type Metric = usize;

            fn load(&self) -> usize;
        }

        impl Routed for Node {
            fn contains(&self, _chain: &i32, _criteria: &BlockCriteria) -> bool;
            fn contains_not_available(&self, _chain: &i32, _criteria: &BlockCriteria) -> bool;
            fn last_seqno(&self) -> Option<i32>;
        }
    }

    fn ready_node(name: &'static str, seqno: watch::Receiver<i32>) -> MockNode {
        let mut service = MockNode::new();
        let updates = seqno.clone();
        service
            .expect_clone()
            .returning(move || ready_node(name, updates.clone()));
        service
            .expect_last_seqno()
            .returning(move || Some(*seqno.borrow()));
        service
            .expect_poll_ready()
            .returning(|_| Poll::Ready(Ok(())));
        service.expect_call().returning(move |_| ready(Ok(name)));
        service.expect_load().return_const(0_usize);
        service
    }

    fn busy_node() -> MockNode {
        let mut node = MockNode::new();
        node.expect_clone().returning(busy_node);
        node.expect_last_seqno().return_const(Some(20));
        node.expect_poll_ready().returning(|_| Poll::Pending);
        node
    }

    fn fail_and_advance(advance: watch::Sender<i32>) -> MockNode {
        let mut node = MockNode::new();
        let updates = advance.clone();
        node.expect_clone()
            .returning(move || fail_and_advance(updates.clone()));
        node.expect_last_seqno().return_const(Some(20));
        node.expect_poll_ready().returning(|_| Poll::Ready(Ok(())));
        node.expect_load().return_const(0_usize);
        node.expect_call().returning(move |_| {
            advance.send(21).unwrap();
            ready(Err("request failed".into()))
        });
        node
    }

    fn failing_node() -> MockNode {
        let mut node = MockNode::new();
        node.expect_clone().returning(failing_node);
        node.expect_last_seqno().return_const(Some(20));
        node.expect_poll_ready()
            .returning(|_| Poll::Ready(Err("node failed".into())));
        node
    }
}
