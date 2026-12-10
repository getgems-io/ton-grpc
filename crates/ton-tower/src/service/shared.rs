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

/// Shares a service across clones, including services that remember only the last readiness waker.
/// Another clone can use available capacity between a readiness check and dispatch.
/// Each call checks readiness for its request type again before dispatching.
#[derive(Debug)]
pub struct SharedService<S> {
    shared: Arc<Shared<S>>,
    waiter: Option<Pin<Box<OwnedNotified>>>,
}

impl<S> SharedService<S> {
    pub fn new(service: S) -> Self {
        let waiters = Arc::new(Notify::new());
        let waker = Waker::from(Arc::new(NotifyWaiters(waiters.clone())));
        Self {
            shared: Arc::new(Shared {
                service: Mutex::new(service),
                waiters,
                waker,
            }),
            waiter: None,
        }
    }
}

impl<S> Clone for SharedService<S> {
    fn clone(&self) -> Self {
        Self {
            shared: self.shared.clone(),
            waiter: None,
        }
    }
}

impl<S: Service<Req>, Req> Service<Req> for SharedService<S> {
    type Response = S::Response;
    type Error = S::Error;
    type Future = ResponseFuture<S, Req>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.poll_ready_inner::<Req>(cx).map_ok(|_| ())
    }

    fn call(&mut self, request: Req) -> Self::Future {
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
        self.shared.service.lock().unwrap().load()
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
    type Output = Result<S::Response, S::Error>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        if let Some(service) = this.service {
            let ready = ready!(service.poll_ready_inner::<Req>(cx));
            let request = this
                .request
                .take()
                .expect("request is present until dispatch");
            let response = ready.map(|mut inner| inner.call(request));
            *this.service = None;
            this.response.set(response?.fuse());
        }
        this.response.poll(cx)
    }
}

#[derive(Debug)]
struct Shared<S> {
    service: Mutex<S>,
    waiters: Arc<Notify>,
    waker: Waker,
}

/// The inner service wakes this once for all clones waiting on readiness.
struct NotifyWaiters(Arc<Notify>);

impl Wake for NotifyWaiters {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.notify_waiters();
    }
}

impl<S> SharedService<S> {
    fn poll_ready_inner<Req>(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<MutexGuard<'_, S>, S::Error>>
    where
        S: Service<Req>,
    {
        let mut service = self.shared.service.lock().unwrap();
        let mut inner_cx = Context::from_waker(&self.shared.waker);

        loop {
            if let Poll::Ready(result) = service.poll_ready(&mut inner_cx) {
                self.waiter = None;
                return Poll::Ready(result.map(|()| service));
            }
            if let Some(waiter) = &mut self.waiter {
                if waiter.as_mut().poll(cx).is_ready() {
                    self.waiter = None;
                    cx.waker().wake_by_ref();
                }
                return Poll::Pending;
            }

            // A wake could have raced with the first poll. Subscribe before checking again.
            self.waiter = Some(Box::pin(self.shared.waiters.clone().notified_owned()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{SharedLayer, SharedService};
    use crate::service::reconnect::Reconnect;
    use futures::FutureExt;
    use futures::channel::oneshot;
    use futures::executor::LocalPool;
    use futures::task::LocalSpawnExt;
    use std::cell::Cell;
    use std::convert::Infallible;
    use std::future::{Ready, poll_fn, ready};
    use std::pin::pin;
    use std::task::{Context, Poll};
    use tower::limit::ConcurrencyLimit;
    use tower::load::Load;
    use tower::util::future_service;
    use tower::{Layer, Service, ServiceExt, service_fn};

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

        assert!(failed.unwrap().is_err());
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
    fn readiness_depends_on_the_request_type() {
        let mut shared = SharedService::new(Counter(0));
        let amount = 1;

        let pending = ServiceExt::<()>::ready(&mut shared)
            .now_or_never()
            .is_none();
        let available = shared.oneshot(&amount).now_or_never();

        assert!(pending);
        assert_eq!(available, Some(Ok(1)));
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

        let results = connections.map(|connection| {
            SharedService::new(future_service(ready(connection)))
                .call(())
                .now_or_never()
        });

        assert_eq!(
            results,
            [Some(Err("connect failed")), Some(Err("call failed"))]
        );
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
        type Future = Ready<Result<(), Infallible>>;

        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
            Poll::Pending
        }

        fn call(&mut self, (): ()) -> Self::Future {
            unreachable!("this request type is never ready")
        }
    }
}
