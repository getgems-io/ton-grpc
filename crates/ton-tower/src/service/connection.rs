//! One connection factory per node. Clones of the transport must be handles to
//! the same connection. Only the manager task creates new transports.
use crate::actor::AbortOnDropHandle;
use futures::{StreamExt, future::BoxFuture};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, ready};
use std::time::Duration;
use tokio::sync::watch;
use tokio_stream::wrappers::WatchStream;
use tower::Service;
use tower::load::{CompleteOnResponse, Load, PeakEwma};

type ReconnectSignal = watch::Sender<Option<Arc<anyhow::Error>>>;

/// Each generation has its own reconnect signal. A stale clone cannot
/// invalidate a newer connection.
#[derive(Clone)]
enum State<S> {
    Connecting,
    Connected(S, ReconnectSignal),
    Failed(Arc<anyhow::Error>, Option<ReconnectSignal>),
}

#[derive(Debug, thiserror::Error)]
#[error("{source}")]
pub struct ConnectError {
    #[source]
    source: Arc<anyhow::Error>,
    pub(crate) retryable: bool,
}

pub struct ConnectionManager<S> {
    rx: watch::Receiver<State<S>>,
    waiter: Option<WatchStream<State<S>>>,
    current: State<S>,
    load: Arc<Mutex<PeakEwma<TrackResponse>>>,
    task: Arc<AbortOnDropHandle<()>>,
}

impl<S> Clone for ConnectionManager<S> {
    fn clone(&self) -> Self {
        Self {
            rx: self.rx.clone(),
            waiter: None,
            current: State::Connecting,
            load: self.load.clone(),
            task: self.task.clone(),
        }
    }
}

impl<S: Clone + Send + Sync + 'static> ConnectionManager<S> {
    pub fn new<M, T>(mut factory: M, target: T, default_rtt: Duration, decay: Duration) -> Self
    where
        M: Service<T, Response = S, Future: Send> + Send + 'static,
        M::Error: Into<anyhow::Error> + Send,
        T: Clone + Send + 'static,
    {
        let (tx, rx) = watch::channel(State::Connecting);
        let task = tokio::spawn(async move {
            let mut last_error = None;
            loop {
                // Publish the cause during backoff. If the factory is already
                // ready, waiters can proceed directly to the next connection.
                let ready = std::future::poll_fn(|cx| {
                    let result = factory.poll_ready(cx);
                    if result.is_pending()
                        && let Some(error) = last_error.take()
                    {
                        tx.send_replace(State::Failed(error, None));
                    }
                    result
                })
                .await;
                if let Err(error) = ready {
                    tx.send_replace(State::Failed(Arc::new(error.into()), None));
                    return;
                }
                tx.send_replace(State::Connecting);
                let (reconnect, mut reason) = watch::channel(None);
                let state = match factory.call(target.clone()).await {
                    Ok(service) => State::Connected(service, reconnect),
                    Err(error) => State::Failed(Arc::new(error.into()), Some(reconnect)),
                };
                tx.send_replace(state);
                if reason.changed().await.is_err() {
                    return;
                }
                last_error = reason.borrow().clone();
            }
        });
        let load = PeakEwma::new(
            TrackResponse,
            default_rtt,
            decay.as_nanos() as f64,
            CompleteOnResponse::default(),
        );
        Self {
            rx,
            waiter: None,
            current: State::Connecting,
            load: Arc::new(Mutex::new(load)),
            task: Arc::new(AbortOnDropHandle::new(task)),
        }
    }

    /// Observe failures before the node has enough routing data to serve
    /// requests. Register for changes even after a failure so discovery can
    /// continue to track recovery without reserving request capacity.
    pub fn poll_connection_error(&mut self, cx: &mut Context<'_>) -> Option<ConnectError> {
        loop {
            let error = match &*self.rx.borrow_and_update() {
                State::Failed(source, _) => Some(ConnectError {
                    source: source.clone(),
                    retryable: false,
                }),
                _ => None,
            };
            let waiter = self
                .waiter
                .get_or_insert_with(|| WatchStream::from_changes(self.rx.clone()));
            match waiter.poll_next_unpin(cx) {
                Poll::Ready(Some(_)) => self.waiter = None,
                Poll::Ready(None) | Poll::Pending => return error,
            }
        }
    }
}

impl<S, R> Service<R> for ConnectionManager<S>
where
    S: Service<R, Future: Send, Error: Into<anyhow::Error>> + Clone + Send + Sync + 'static,
    R: Send + 'static,
{
    type Response = S::Response;
    type Error = anyhow::Error;
    type Future = BoxFuture<'static, anyhow::Result<S::Response>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<anyhow::Result<()>> {
        loop {
            if matches!(self.current, State::Connecting) {
                self.current = self.rx.borrow_and_update().clone();
                if let State::Failed(_, Some(signal)) = &self.current
                    && signal.borrow().is_some()
                {
                    self.current = State::Connecting;
                }
            }

            match &mut self.current {
                // P2C discards readiness errors. Deliver the original failure
                // through call, even if readiness is polled repeatedly.
                State::Failed(..) => {
                    self.waiter = None;
                    return Poll::Ready(Ok(()));
                }
                State::Connected(service, reconnect) if reconnect.borrow().is_none() => {
                    match service.poll_ready(cx) {
                        Poll::Ready(Ok(())) => {
                            self.waiter = None;
                            return Poll::Ready(Ok(()));
                        }
                        Poll::Ready(Err(error)) => {
                            let _ = reconnect.send(Some(Arc::new(error.into())));
                        }
                        Poll::Pending => {}
                    }
                }
                _ => {}
            }

            // Also listen for replacement while the transport itself is
            // pending. Another clone may have detected a disconnect.
            let waiter = self
                .waiter
                .get_or_insert_with(|| WatchStream::from_changes(self.rx.clone()));
            if ready!(waiter.poll_next_unpin(cx)).is_none() {
                return Poll::Ready(Err(anyhow::anyhow!("connection manager stopped")));
            }
            self.current = State::Connecting;
            self.waiter = None;
        }
    }

    fn call(&mut self, request: R) -> Self::Future {
        let state = std::mem::replace(&mut self.current, State::Connecting);
        let load = self.load.clone();
        Box::pin(async move {
            let mut service = match state {
                State::Connected(service, _) => service,
                State::Failed(source, signal) => {
                    let retryable = signal.is_some();
                    if let Some(signal) = signal {
                        let _ = signal.send(Some(source.clone()));
                    }
                    let message = format!("connection failed: {source}");
                    return Err(
                        anyhow::Error::new(ConnectError { source, retryable }).context(message)
                    );
                }
                State::Connecting => panic!("poll_ready must precede call"),
            };
            let future = service.call(request);
            let response = load.lock().unwrap().call(future);
            response.await.map_err(Into::into)
        })
    }
}

impl<S> Load for ConnectionManager<S> {
    type Metric = (bool, tower::load::peak_ewma::Cost);

    fn load(&self) -> Self::Metric {
        // A failure is ready only so a lone candidate can return its cause.
        // Prefer a connected peer regardless of its latency.
        let failed = matches!(self.current, State::Failed(..));
        (failed, self.load.lock().unwrap().load())
    }
}

// PeakEwma counts outstanding handles. Feed it the response futures so
// every clone shares one estimate without locking around transport code.
struct TrackResponse;

impl<F, T, E> Service<F> for TrackResponse
where
    F: Future<Output = Result<T, E>>,
{
    type Response = T;
    type Error = E;
    type Future = F;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), E>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, response: F) -> F {
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{FutureExt, stream::FuturesUnordered};
    use std::convert::Infallible;
    use std::future::{Ready, ready};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::oneshot;
    use tower::{ServiceExt, limit::ConcurrencyLimit, service_fn};

    #[tokio::test]
    async fn repeated_readiness_delivers_the_failure_before_retrying() {
        let (disconnected, first_attempt) = oneshot::channel();
        let (connected, retry) = oneshot::channel();
        drop(disconnected);
        let mut attempts = [first_attempt, retry].into_iter();
        let mut client = manager(service_fn(move |()| attempts.next().unwrap()));
        client.ready().await.unwrap();

        let failed = client.ready().await.unwrap().call(1).now_or_never();
        connected
            .send(service_fn(|n| ready(Ok::<_, Infallible>(n))))
            .unwrap();
        let recovered = client.oneshot(2).await;

        let error = failed.unwrap().unwrap_err();
        assert!(error.root_cause().is::<oneshot::error::RecvError>());
        assert_eq!(recovered.unwrap(), 2);
    }

    #[tokio::test]
    async fn one_reconnect_resumes_background_and_foreground_after_last_waiter_cancels() {
        let (connected, connecting) = oneshot::channel();
        let mut attempts = [Ok(Transport::disconnected()), Err(connecting)].into_iter();
        let client = manager(service_fn(move |()| {
            let attempt = attempts.next().unwrap();
            async move {
                match attempt {
                    Ok(service) => Ok(service),
                    Err(wait) => wait.await,
                }
            }
        }));
        let mut waiting =
            FuturesUnordered::from_iter([client.clone().oneshot(1), client.clone().oneshot(2)]);
        let mut cancelled = Box::pin(client.oneshot(3));
        let pending = futures::poll!(waiting.next());
        let last = futures::poll!(cancelled.as_mut());

        drop(cancelled);
        let service = Transport::default();
        connected.send(service.clone()).unwrap();
        let mut responses = waiting.map(Result::unwrap).collect::<Vec<_>>().await;
        responses.sort();

        assert!(pending.is_pending() && last.is_pending());
        assert_eq!(responses, [1, 2]);
        assert_eq!(service.calls.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn unpolled_call_does_not_dispatch_and_readiness_is_typed() {
        let service = Transport::default();
        let inner = service.clone();
        let client = manager(service_fn(move |()| {
            ready(Ok::<_, Infallible>(inner.clone()))
        }));
        let mut client = ConcurrencyLimit::new(client, 1);
        let mut pending = Box::pin(client.clone().oneshot(()));
        let blocked = futures::poll!(pending.as_mut());

        drop(pending);
        let response = ServiceExt::<u32>::ready(&mut client)
            .await
            .unwrap()
            .call(42);
        drop(response);
        let result = client.oneshot(7).await;

        assert!(blocked.is_pending());
        assert_eq!(result.unwrap(), 7);
        assert_eq!(service.calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn cancelling_an_inflight_response_releases_capacity_and_drops_the_request() {
        let inner = service_fn(|rx: oneshot::Receiver<u32>| rx);
        let client = manager(service_fn(move |()| ready(Ok::<_, Infallible>(inner))));
        let mut limited = ConcurrencyLimit::new(client, 1);
        let (first, rx) = oneshot::channel();
        let mut busy = Box::pin(limited.ready().await.unwrap().call(rx));
        let (second, rx) = oneshot::channel();
        let mut waiting = FuturesUnordered::from_iter([limited.oneshot(rx)]);
        let started = futures::poll!(busy.as_mut());
        let blocked = futures::poll!(waiting.next());

        second.send(2).unwrap();
        drop(busy);
        let result = waiting.next().await;

        assert!(started.is_pending() && blocked.is_pending());
        assert!(first.is_closed());
        assert_eq!(result.unwrap().unwrap(), 2);
    }

    #[tokio::test]
    async fn dropping_the_last_handle_aborts_the_connect_attempt() {
        let (mut tx, rx) = oneshot::channel::<Transport>();
        let mut rx = Some(rx);
        let client = manager(service_fn(move |()| rx.take().unwrap()));
        let mut waiting = Box::pin(client.oneshot(1));
        let pending = futures::poll!(waiting.as_mut());

        drop(waiting);
        tx.closed().await;

        assert!(pending.is_pending());
    }

    #[tokio::test]
    async fn terminal_factory_failure_reaches_every_waiter_without_retrying() {
        let (tx, rx) =
            oneshot::channel::<tower::util::BoxService<(), Transport, oneshot::error::RecvError>>();
        let client = manager(tower::util::future_service(rx));
        let mut waiting =
            FuturesUnordered::from_iter([client.clone().oneshot(1), client.oneshot(2)]);
        let pending = futures::poll!(waiting.next());

        drop(tx);
        let results = waiting.collect::<Vec<_>>().await;

        assert!(pending.is_pending());
        assert_eq!(results.len(), 2);
        for result in results {
            assert!(
                result
                    .unwrap_err()
                    .root_cause()
                    .is::<oneshot::error::RecvError>()
            );
        }
    }

    #[tokio::test]
    async fn other_request_types_can_dispatch_while_one_type_is_pending() {
        let mut client = manager(service_fn(|()| {
            ready(Ok::<_, Infallible>(Transport::default()))
        }));
        ServiceExt::<u32>::ready(&mut client).await.unwrap();

        let pending = ServiceExt::<()>::ready(&mut client)
            .now_or_never()
            .is_none();
        let response = client.oneshot(42).now_or_never();

        assert!(pending);
        assert_eq!(response.unwrap().unwrap(), 42);
    }

    #[tokio::test]
    async fn one_pending_response_does_not_block_another_and_counts_towards_shared_load() {
        let inner = service_fn(|rx: oneshot::Receiver<u32>| rx);
        let mut client = manager(service_fn(move |()| ready(Ok::<_, Infallible>(inner))));
        let (first, rx) = oneshot::channel();
        let idle = client.load();
        let mut busy = Box::pin(client.ready().await.unwrap().call(rx));
        let (second, next) = oneshot::channel();

        let pending = futures::poll!(busy.as_mut());
        let load = client.clone().load();
        second.send(2).unwrap();
        let response = client.oneshot(next).await;
        first.send(1).unwrap();

        assert!(pending.is_pending());
        assert!(load > idle);
        assert_eq!(response.unwrap(), 2);
        assert_eq!(busy.await.unwrap(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_waiters_receive_the_cause_during_factory_backoff() {
        let factory = tower::ServiceBuilder::new()
            .rate_limit(1, Duration::from_secs(60))
            .service(service_fn(|()| {
                ready(Err::<Transport, _>(std::io::Error::from(
                    std::io::ErrorKind::ConnectionRefused,
                )))
            }));
        let client = manager(factory);
        let start = tokio::time::Instant::now();

        let (first, second) = tokio::join!(client.clone().oneshot(1), client.oneshot(2));

        assert!(first.unwrap_err().root_cause().is::<std::io::Error>());
        assert!(second.unwrap_err().root_cause().is::<std::io::Error>());
        assert_eq!(start.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn terminal_failure_does_not_consume_the_request_retry_budget() {
        use crate::request::Sync;
        use crate::service::error::ErrorService;
        use crate::service::retry::RetryPolicy;
        use crate::service::timeout::Timeout;
        use tower::retry::{Retry, budget::TpsBudget};
        use tower::util::{BoxCloneSyncService, BoxService, future_service};

        type Client = BoxCloneSyncService<Sync, (), Infallible>;
        let (tx, rx) = oneshot::channel::<BoxService<(), Client, oneshot::error::RecvError>>();
        let node = ErrorService::new(Timeout::new(
            manager(future_service(rx)),
            Duration::from_secs(5),
        ));
        let policy = RetryPolicy::new(TpsBudget::default(), 128, Duration::from_secs(4));
        let retry = Retry::new(policy, node.map_err(Into::<tower::BoxError>::into));
        let client = ErrorService::new(Timeout::new(retry, Duration::from_secs(10)));
        let start = tokio::time::Instant::now();

        drop(tx);
        let error = client.oneshot(Sync::default()).await.unwrap_err();

        assert!(error.root_cause().is::<oneshot::error::RecvError>());
        assert_eq!(start.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn a_broken_transport_reports_its_cause_while_reconnect_is_rate_limited() {
        let factory = tower::ServiceBuilder::new()
            .rate_limit(1, Duration::from_secs(60))
            .service(service_fn({
                let mut connections = [Transport::disconnected(), Transport::default()].into_iter();
                move |()| ready(Ok::<_, Infallible>(connections.next().unwrap()))
            }));
        let client = manager(factory);
        let start = tokio::time::Instant::now();

        let failed = client.clone().oneshot(1).await;
        let elapsed = start.elapsed();
        tokio::time::advance(Duration::from_secs(60)).await;
        tokio::task::yield_now().await;
        let recovered = client.oneshot(2).await;

        assert_eq!(failed.unwrap_err().root_cause().to_string(), "disconnected");
        assert_eq!(elapsed, Duration::ZERO);
        assert_eq!(recovered.unwrap(), 2);
    }

    #[tokio::test]
    async fn wake_inside_transport_readiness_reaches_the_request() {
        let client = manager(service_fn(|()| {
            ready(Ok::<_, Infallible>(Transport {
                yield_once: true,
                ..Transport::default()
            }))
        }));

        let result = client.oneshot(42).await;

        assert_eq!(result.unwrap(), 42);
    }

    fn manager<M>(factory: M) -> ConnectionManager<M::Response>
    where
        M: Service<(), Response: Clone + Send + Sync + 'static, Future: Send> + Send + 'static,
        M::Error: Into<anyhow::Error> + Send,
    {
        ConnectionManager::new(
            factory,
            (),
            Duration::from_millis(70),
            Duration::from_secs(10),
        )
    }

    #[derive(Debug, Default, Clone)]
    struct Transport {
        disconnected: bool,
        yield_once: bool,
        calls: Arc<AtomicUsize>,
    }

    impl Transport {
        fn disconnected() -> Self {
            Self {
                disconnected: true,
                ..Self::default()
            }
        }
    }

    impl Service<u32> for Transport {
        type Response = u32;
        type Error = anyhow::Error;
        type Future = Ready<anyhow::Result<u32>>;

        fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<anyhow::Result<()>> {
            if std::mem::take(&mut self.yield_once) {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            if self.disconnected {
                return Poll::Ready(Err(anyhow::anyhow!("disconnected")));
            }
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, n: u32) -> Self::Future {
            self.calls.fetch_add(1, Ordering::Relaxed);
            ready(Ok(n))
        }
    }

    impl Service<()> for Transport {
        type Response = ();
        type Error = Infallible;
        type Future = Ready<Result<(), Infallible>>;

        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
            Poll::Pending
        }

        fn call(&mut self, _: ()) -> Self::Future {
            unreachable!()
        }
    }
}
