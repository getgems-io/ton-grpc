use metrics::Gauge;
use pin_project::pin_project;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use tower::Service;
use tower::load::Load;

#[derive(Clone, Debug)]
pub struct ConcurrencyMetric<S> {
    inner: S,
    liteserver_id: String,
    inflight: Gauge,
}

impl<S> ConcurrencyMetric<S> {
    pub fn new(inner: S, liteserver_id: String) -> Self {
        metrics::describe_counter!("ton_liteserver_requests_total", "Total count of requests");
        metrics::describe_gauge!("ton_liteserver_requests", "Number of concurrent requests");

        let inflight =
            metrics::gauge!("ton_liteserver_requests", "liteserver_id" => liteserver_id.clone());

        Self {
            inner,
            liteserver_id,
            inflight,
        }
    }

    pub fn get_ref(&self) -> &S {
        &self.inner
    }
}

impl<S, Request> Service<Request> for ConcurrencyMetric<S>
where
    S: Service<Request>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = ResponseFuture<S::Future>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request) -> Self::Future {
        let req_type = std::any::type_name::<Request>();

        metrics::counter!(
            "ton_liteserver_requests_total",
            "liteserver_id" => self.liteserver_id.clone(),
            "request_type" => req_type
        )
        .increment(1);

        let future = self.inner.call(req);

        ResponseFuture::new(future, self.inflight.clone())
    }
}

impl<S: Load> Load for ConcurrencyMetric<S> {
    type Metric = S::Metric;

    fn load(&self) -> Self::Metric {
        self.inner.load()
    }
}

struct InFlight(Gauge);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.decrement(1);
    }
}

#[pin_project]
pub struct ResponseFuture<T> {
    #[pin]
    inner: Option<T>,
    inflight: Option<InFlight>,
}

impl<T> ResponseFuture<T> {
    pub fn new(inner: T, inflight: Gauge) -> ResponseFuture<T> {
        inflight.increment(1);

        Self {
            inner: Some(inner),
            inflight: Some(InFlight(inflight)),
        }
    }
}

impl<F, T, E> Future for ResponseFuture<F>
where
    F: Future<Output = Result<T, E>>,
{
    type Output = Result<T, E>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        let future = this
            .inner
            .as_mut()
            .as_pin_mut()
            .expect("polled after completion");
        let result = ready!(future.poll(cx));
        this.inner.set(None);
        this.inflight.take();
        Poll::Ready(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use metrics_exporter_prometheus::PrometheusBuilder;
    use std::convert::Infallible;
    use std::future::ready;
    use tower::load::Constant;
    use tower::{ServiceExt, service_fn};

    #[tokio::test]
    async fn completed_response_releases_capacity_before_the_future_is_dropped() {
        let inner = service_fn(|()| ready(Ok::<_, Infallible>(())));
        let limited = tower::limit::ConcurrencyLimit::new(inner, 1);
        let mut service = ConcurrencyMetric::new(limited, "node".into());
        let mut completed = service.ready().await.unwrap().call(());

        (&mut completed).await.unwrap();
        let next = futures::poll!(service.clone().oneshot(()));

        assert!(next.is_ready());
    }

    #[test]
    fn forwards_the_inner_load() {
        let service = ConcurrencyMetric::new(Constant::new((), 42), "node".into());

        let load = service.load();

        assert_eq!(load, 42);
    }

    #[tokio::test]
    async fn prometheus_tracks_requests_across_clones_until_completion_or_cancellation() {
        let recorder = PrometheusBuilder::new().build_recorder();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let handle = recorder.handle();
        let inner = service_fn(|()| ready(Ok::<_, Infallible>(())));
        let mut service = ConcurrencyMetric::new(inner, "node".into());

        let cancelled = service.clone().ready().await.unwrap().call(());
        let mut completed = service.ready().await.unwrap().call(());
        let active = handle.render();
        (&mut completed).await.unwrap();
        let remaining = handle.render();
        drop(completed);
        drop(cancelled);
        let idle = handle.render();

        assert!(active.contains(r#"ton_liteserver_requests{liteserver_id="node"} 2"#));
        assert!(remaining.contains(r#"ton_liteserver_requests{liteserver_id="node"} 1"#));
        assert!(idle.contains(r#"ton_liteserver_requests{liteserver_id="node"} 0"#));
        assert!(idle.contains(
            r#"ton_liteserver_requests_total{liteserver_id="node",request_type="()"} 2"#
        ));
    }
}
