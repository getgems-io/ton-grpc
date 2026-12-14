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

#[derive(Debug)]
pub struct SharedService<S> {
    inner: Arc<Mutex<S>>,
    readiness: Arc<Readiness>,
    waiter: Option<Pin<Box<OwnedNotified>>>,
}

// The inner service may retain only the last waker passed to poll_ready.
#[derive(Debug, Default)]
struct Readiness(Arc<Notify>);

impl Wake for Readiness {
    fn wake(self: Arc<Self>) {
        self.0.notify_waiters();
    }
}

impl<S> Clone for SharedService<S> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            readiness: Arc::clone(&self.readiness),
            waiter: None,
        }
    }
}

impl<S> SharedService<S> {
    pub fn new(inner: S) -> Self {
        Self::from_inner(Arc::new(Mutex::new(inner)))
    }

    fn from_inner(inner: Arc<Mutex<S>>) -> Self {
        Self {
            inner,
            readiness: Arc::default(),
            waiter: None,
        }
    }

    fn poll_ready_locked<Req>(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<MutexGuard<'_, S>, S::Error>>
    where
        S: Service<Req>,
    {
        let Ok(mut service) = self.inner.try_lock() else {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        };

        self.waiter = None;
        // Subscribe before polling so a wake during poll_ready is also observed.
        let notified = self.readiness.0.clone().notified_owned();
        let waker = Waker::from(self.readiness.clone());
        match service.poll_ready(&mut Context::from_waker(&waker)) {
            Poll::Ready(result) => Poll::Ready(result.map(|()| service)),
            Poll::Pending => {
                drop(service);
                let mut waiter = Box::pin(notified);
                if waiter.as_mut().poll(cx).is_ready() {
                    cx.waker().wake_by_ref();
                } else {
                    self.waiter = Some(waiter);
                }
                Poll::Pending
            }
        }
    }
}

impl<S, Req> Service<Req> for SharedService<S>
where
    S: Service<Req>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = ResponseFuture<S, Req>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.poll_ready_locked::<Req>(cx).map_ok(drop)
    }

    fn call(&mut self, req: Req) -> Self::Future {
        ResponseFuture::from_shared(self.clone(), req)
    }
}

impl<S> Load for SharedService<S>
where
    S: Load,
{
    type Metric = S::Metric;

    fn load(&self) -> Self::Metric {
        self.inner.lock().unwrap().load()
    }
}

#[pin_project]
pub struct ResponseFuture<S: Service<Req>, Req> {
    request: Option<Req>,
    #[pin]
    state: ResponseState<S, Req>,
}

#[pin_project(project = ResponseStateProj)]
enum ResponseState<S, Req>
where
    S: Service<Req>,
{
    Locking {
        service: SharedService<S>,
    },
    Waiting {
        #[pin]
        future: S::Future,
    },
}

impl<S, Req> ResponseFuture<S, Req>
where
    S: Service<Req>,
{
    pub fn new(service: Arc<Mutex<S>>, request: Req) -> Self {
        Self::from_shared(SharedService::from_inner(service), request)
    }

    fn from_shared(service: SharedService<S>, request: Req) -> Self {
        Self {
            request: Some(request),
            state: ResponseState::Locking { service },
        }
    }
}

impl<S, Req> Future for ResponseFuture<S, Req>
where
    S: Service<Req>,
{
    type Output = Result<S::Response, S::Error>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();

        loop {
            match this.state.as_mut().project() {
                ResponseStateProj::Locking { service } => {
                    let future = {
                        let mut guard = ready!(service.poll_ready_locked::<Req>(cx))?;
                        let req = this
                            .request
                            .take()
                            .expect("Future was polled after completion");
                        guard.call(req)
                    };

                    this.state.set(ResponseState::Waiting { future });
                }
                ResponseStateProj::Waiting { future } => {
                    let response = ready!(future.poll(cx));

                    return Poll::Ready(response);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{StreamExt, stream::FuturesUnordered};
    use std::convert::Infallible;
    use std::future::pending;
    use tower::{ServiceExt, limit::ConcurrencyLimit, service_fn};

    #[tokio::test]
    async fn cancelling_the_last_waiter_does_not_stall_an_earlier_request() {
        let inner = service_fn(|block| async move {
            if block {
                pending::<()>().await;
            }
            Ok::<_, Infallible>(())
        });
        let mut service = SharedService::new(ConcurrencyLimit::new(inner, 1));
        let mut busy = Box::pin(service.ready().await.unwrap().call(true));
        let request = service.ready().await.unwrap().call(false);
        let mut cancelled = Box::pin(service.ready().await.unwrap().call(false));
        let mut waiting = FuturesUnordered::from_iter([request]);
        let in_flight = futures::poll!(busy.as_mut());
        let first = futures::poll!(waiting.next());
        let last = futures::poll!(cancelled.as_mut());

        drop(cancelled);
        drop(busy);
        let result = futures::poll!(waiting.next());

        assert!(in_flight.is_pending() && first.is_pending() && last.is_pending());
        assert!(matches!(result, Poll::Ready(Some(Ok(())))));
    }
}
