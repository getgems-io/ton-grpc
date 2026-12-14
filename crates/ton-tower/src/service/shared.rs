use futures::future::{Fuse, FutureExt};
use pin_project::pin_project;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Wake, Waker, ready};
use tokio::sync::{Notify, futures::OwnedNotified};
use tower::load::Load;
use tower::{Layer, Service};

#[derive(Default)]
pub struct SharedLayer;

impl<S> Layer<S> for SharedLayer {
    type Service = SharedService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        SharedService::new(inner)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum SharedError<E> {
    /// A previous readiness check failed on this service or one of its clones.
    #[error("shared service is closed")]
    Closed,
    /// The inner service failed a readiness check, including the one at dispatch.
    #[error("{0}")]
    Readiness(E),
    /// A single request failed after dispatch.
    #[error("{0}")]
    Service(E),
}

type SharedResult<T, E> = Result<T, SharedError<E>>;

/// Each clone stays ready until its next call, regardless of request type.
/// Dispatch rechecks capacity because another clone may have used it.
/// A readiness error closes all clones. A response error only affects its request.
#[derive(Debug)]
pub struct SharedService<S> {
    inner: Arc<Mutex<Inner<S>>>,
    readiness: Readiness,
}

#[derive(Debug)]
struct Inner<S> {
    service: S,
    closed: bool,
    waiters: Arc<Notify>,
    waker: Waker,
}

#[derive(Debug)]
enum Readiness {
    Idle,
    Waiting(Pin<Box<OwnedNotified>>),
    Ready,
}

impl<S> SharedService<S> {
    pub fn new(service: S) -> Self {
        let waiters = Arc::new(Notify::new());
        let waker = Waker::from(Arc::new(NotifyWaiters(waiters.clone())));
        Self {
            inner: Arc::new(Mutex::new(Inner {
                service,
                closed: false,
                waiters,
                waker,
            })),
            readiness: Readiness::Idle,
        }
    }

    fn poll_ready_inner<Req>(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<SharedResult<MutexGuard<'_, Inner<S>>, S::Error>>
    where
        S: Service<Req>,
    {
        let mut inner = self.inner.lock().unwrap();
        if inner.closed {
            return Poll::Ready(Err(SharedError::Closed));
        }
        if matches!(self.readiness, Readiness::Ready) {
            return Poll::Ready(Ok(inner));
        }

        loop {
            let Inner { service, waker, .. } = &mut *inner;
            match service.poll_ready(&mut Context::from_waker(waker)) {
                Poll::Ready(Ok(())) => {
                    self.readiness = Readiness::Ready;
                    return Poll::Ready(Ok(inner));
                }
                Poll::Ready(Err(error)) => {
                    inner.closed = true;
                    let waker = inner.waker.clone();
                    drop(inner);
                    waker.wake();
                    return Poll::Ready(Err(SharedError::Readiness(error)));
                }
                Poll::Pending => {}
            }

            if let Readiness::Waiting(waiter) = &mut self.readiness {
                drop(inner);
                if waiter.as_mut().poll(cx).is_ready() {
                    self.readiness = Readiness::Idle;
                    cx.waker().wake_by_ref();
                }
                return Poll::Pending;
            }
            // Subscribe before rechecking so a wake during the first poll isn't lost.
            self.readiness = Readiness::Waiting(Box::pin(inner.waiters.clone().notified_owned()));
        }
    }
}

impl<S> Clone for SharedService<S> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            readiness: Readiness::Idle,
        }
    }
}

impl<S: Service<Req>, Req> Service<Req> for SharedService<S> {
    type Response = S::Response;
    type Error = SharedError<S::Error>;
    type Future = ResponseFuture<S, Req>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.poll_ready_inner::<Req>(cx).map_ok(drop)
    }

    fn call(&mut self, request: Req) -> Self::Future {
        self.readiness = Readiness::Idle;
        ResponseFuture {
            service: Some(self.clone()),
            request: Some(request),
            response: Fuse::terminated(),
        }
    }
}

impl<S: Load> Load for SharedService<S> {
    type Metric = S::Metric;

    fn load(&self) -> Self::Metric {
        self.inner.lock().unwrap().service.load()
    }
}

/// Dispatches on first poll with capacity, then drives the response independently.
#[pin_project]
pub struct ResponseFuture<S: Service<Req>, Req> {
    service: Option<SharedService<S>>,
    request: Option<Req>,
    #[pin]
    response: Fuse<S::Future>,
}

impl<S: Service<Req>, Req> Future for ResponseFuture<S, Req> {
    type Output = SharedResult<S::Response, S::Error>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        if let Some(service) = this.service {
            let ready = ready!(service.poll_ready_inner::<Req>(cx));
            let request = this.request.take().expect("missing request");
            let response = ready.map(|mut inner| inner.service.call(request));
            *this.service = None;
            this.response.set(response?.fuse());
        }
        this.response.poll(cx).map_err(SharedError::Service)
    }
}

/// The inner service wakes this once for all clones waiting on readiness.
struct NotifyWaiters(Arc<Notify>);

impl Wake for NotifyWaiters {
    fn wake(self: Arc<Self>) {
        self.0.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::{SharedError, SharedLayer, SharedService};
    use crate::service::reconnect::Reconnect;
    use futures::FutureExt;
    use futures::channel::oneshot;
    use futures::executor::LocalPool;
    use futures::task::LocalSpawnExt;
    use std::cell::Cell;
    use std::convert::Infallible;
    use std::future::{Pending, Ready, pending, poll_fn, ready};
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};
    use tower::limit::ConcurrencyLimit;
    use tower::load::Load;
    use tower::util::future_service;
    use tower::{Layer, Service, ServiceExt, service_fn};

    #[test]
    fn one_waiter_gets_the_readiness_error_and_the_other_gets_closed() {
        let mut pool = LocalPool::new();
        let spawner = pool.spawner();
        let (send, receive) = oneshot::channel::<()>();
        let connecting = Box::pin(async move {
            receive.await?;
            Ok::<_, oneshot::Canceled>(service_fn(|()| ready(Ok(()))))
        });
        let shared = SharedService::new(future_service(connecting));
        let a = spawner
            .spawn_local_with_handle(shared.clone().oneshot(()))
            .unwrap();
        let b = spawner.spawn_local_with_handle(shared.oneshot(())).unwrap();
        pool.run_until_stalled();

        drop(send);
        pool.run_until_stalled();

        let errors = [a, b].map(|task| task.now_or_never().unwrap().unwrap_err());
        assert!(errors.contains(&SharedError::Readiness(oneshot::Canceled)));
        assert!(errors.contains(&SharedError::Closed));
    }

    #[test]
    fn readiness_stays_with_one_clone_across_request_types_until_call() {
        let mut cx = Context::from_waker(Waker::noop());
        let mut shared = SharedService::new(ConcurrencyLimit::new(Counter(0), 1));
        let amount = 1;
        let first = Service::<()>::poll_ready(&mut shared, &mut cx);
        let mut active = Box::pin(shared.clone().oneshot(()));
        let busy = active.as_mut().now_or_never();

        let repeated = Service::<&u32>::poll_ready(&mut shared, &mut cx);
        let fresh = Service::<()>::poll_ready(&mut shared.clone(), &mut cx);
        let mut response = pin!(shared.call(&amount));
        let queued = response.as_mut().now_or_never();
        let next = Service::<()>::poll_ready(&mut shared, &mut cx);
        drop(active);
        let completed = response.now_or_never();

        assert!(matches!(first, Poll::Ready(Ok(()))));
        assert!(busy.is_none());
        assert!(matches!(repeated, Poll::Ready(Ok(()))));
        assert!(fresh.is_pending());
        assert!(queued.is_none());
        assert!(next.is_pending());
        assert!(matches!(completed, Some(Ok(1))));
    }

    #[test]
    fn reconnect_resumes_background_and_foreground_requests() {
        let mut pool = LocalPool::new();
        let spawner = pool.spawner();
        let (disconnected, first_attempt) = oneshot::channel();
        let (connected, connecting) = oneshot::channel();
        drop(disconnected);
        let mut attempts = [first_attempt, connecting].into_iter();
        let factory = service_fn(move |()| attempts.next().unwrap());
        let shared = SharedLayer.layer(Reconnect::new(factory, ()));
        let failed = shared.clone().oneshot("before reconnect").now_or_never();
        let background = spawner
            .spawn_local_with_handle(shared.clone().oneshot("background"))
            .unwrap();
        pool.run_until_stalled();
        let foreground = spawner
            .spawn_local_with_handle(shared.oneshot("foreground"))
            .unwrap();
        pool.run_until_stalled();

        let service = service_fn(|request| ready(Ok::<_, oneshot::Canceled>(request)));
        connected.send(service).unwrap();
        pool.run_until_stalled();

        assert!(
            matches!(failed, Some(Err(SharedError::Service(e))) if e.is::<oneshot::Canceled>())
        );
        assert_eq!(
            foreground.now_or_never().map(Result::unwrap),
            Some("foreground")
        );
        assert_eq!(
            background.now_or_never().map(Result::unwrap),
            Some("background")
        );
    }

    #[test]
    fn should_resume_requests_waiting_for_capacity_after_call() {
        let mut pool = LocalPool::new();
        let spawner = pool.spawner();
        let (release, blocked) = oneshot::channel::<()>();
        let blocked = blocked.shared();
        let inner = service_fn(move |()| blocked.clone());
        let mut shared = SharedService::new(ConcurrencyLimit::new(inner, 1));
        let responses = [(), ()].map(|()| shared.ready().now_or_never().unwrap().unwrap().call(()));
        let active = spawner.spawn_local_with_handle(shared.oneshot(())).unwrap();
        pool.run_until_stalled();
        let waiting = responses.map(|response| spawner.spawn_local_with_handle(response).unwrap());
        pool.run_until_stalled();

        release.send(()).unwrap();
        pool.run_until_stalled();

        assert_eq!(active.now_or_never(), Some(Ok(())));
        assert_eq!(waiting.map(|task| task.now_or_never()), [Some(Ok(())); 2]);
    }

    #[test]
    fn a_completed_response_releases_capacity_even_if_its_future_is_kept() {
        let inner = service_fn(|()| ready(Ok::<_, Infallible>(())));
        let mut shared = SharedService::new(ConcurrencyLimit::new(inner, 1));
        let mut first = pin!(shared.call(()));

        let completed = first.as_mut().now_or_never();
        let next = shared.oneshot(()).now_or_never();

        assert_eq!(completed, Some(Ok(())));
        assert_eq!(next, Some(Ok(())));
    }

    #[test]
    fn cancelling_the_last_waiter_preserves_the_earlier_waiters_wakeup() {
        let mut pool = LocalPool::new();
        let (connected, connecting) = oneshot::channel();
        let shared = SharedService::new(future_service(connecting));
        let background = pool
            .spawner()
            .spawn_local_with_handle(shared.clone().oneshot("background"))
            .unwrap();
        pool.run_until_stalled();
        let cancelled = pool
            .spawner()
            .spawn_local_with_handle(shared.oneshot("cancelled"))
            .unwrap();
        pool.run_until_stalled();

        drop(cancelled);
        pool.run_until_stalled();
        let service = service_fn(|request| ready(Ok::<_, oneshot::Canceled>(request)));
        connected.send(service).unwrap();
        pool.run_until_stalled();

        assert_eq!(background.now_or_never(), Some(Ok("background")));
    }

    #[test]
    fn a_wake_inside_poll_ready_reaches_the_waiting_task() {
        let mut pool = LocalPool::new();
        let mut pending_polls = 2;
        let connecting = poll_fn(move |cx| {
            if pending_polls > 0 {
                pending_polls -= 1;
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(Ok::<_, Infallible>(service_fn(|n| ready(Ok(n)))))
        });
        let shared = SharedService::new(future_service(connecting));
        let request = pool
            .spawner()
            .spawn_local_with_handle(shared.oneshot(42))
            .unwrap();

        pool.run_until_stalled();

        assert_eq!(request.now_or_never(), Some(Ok(42)));
    }

    #[test]
    fn clones_dispatch_to_one_service_and_report_its_load() {
        let shared = SharedLayer.layer(Counter(0));
        let amount = 3;

        let first = shared.clone().oneshot(&amount).now_or_never();
        let second = shared.clone().oneshot(&amount).now_or_never();

        assert_eq!(first, Some(Ok(3)));
        assert_eq!(second, Some(Ok(6)));
        assert_eq!(shared.load(), 6);
    }

    #[test]
    fn dropping_an_unpolled_call_does_not_dispatch_it() {
        let mut shared = SharedService::new(Counter(0));
        let amount = 1;
        let response = shared.call(&amount);

        drop(response);

        assert_eq!(shared.load(), 0);
    }

    #[test]
    fn one_pending_response_allows_another_request_to_finish() {
        let dispatched = Cell::new(0);
        let mut shared = SharedService::new(service_fn(|response: oneshot::Receiver<u8>| {
            dispatched.set(dispatched.get() + 1);
            response
        }));
        let (finish_first, first_response) = oneshot::channel();
        let (finish_second, second_response) = oneshot::channel();
        let mut first = pin!(shared.call(first_response));

        let waiting = first.as_mut().now_or_never();
        finish_second.send(2).unwrap();
        let second = shared.oneshot(second_response).now_or_never();
        finish_first.send(1).unwrap();

        assert!(waiting.is_none());
        assert_eq!(second, Some(Ok(2)));
        assert_eq!(first.now_or_never(), Some(Ok(1)));
        assert_eq!(dispatched.get(), 2);
    }

    #[test]
    fn call_forwards_readiness_and_response_errors() {
        let failing = service_fn(|()| ready(Err::<(), _>("call failed")));
        let connections = [Err("connect failed"), Ok(failing)];

        let [connect, call] = connections.map(|connection| {
            SharedService::new(future_service(ready(connection)))
                .call(())
                .now_or_never()
                .unwrap()
                .unwrap_err()
        });

        assert_eq!(connect, SharedError::Readiness("connect failed"));
        assert_eq!(call, SharedError::Service("call failed"));
    }

    struct Counter(u32);

    impl Load for Counter {
        type Metric = u32;

        fn load(&self) -> u32 {
            self.0
        }
    }

    impl Service<&u32> for Counter {
        type Response = u32;
        type Error = Infallible;
        type Future = Ready<Result<u32, Infallible>>;

        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, amount: &u32) -> Self::Future {
            self.0 += amount;
            ready(Ok(self.0))
        }
    }

    impl Service<()> for Counter {
        type Response = ();
        type Error = Infallible;
        type Future = Pending<Result<(), Infallible>>;

        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, (): ()) -> Self::Future {
            pending()
        }
    }
}
