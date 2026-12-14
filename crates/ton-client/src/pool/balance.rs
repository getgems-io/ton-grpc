use crate::route::Routed;
use crate::{Router, ToRoute};
use futures::FutureExt;
use futures::TryFutureExt;
use std::fmt::Debug;
use std::future::Future;
use std::hash::Hash;
use std::pin::Pin;
use std::task::{Context, Poll};
use ton_tower::IntoRequest;
use tower::discover::Discover;
use tower::load::Load;
use tower::{MakeService, Service, ServiceExt};

#[derive(Clone)]
pub struct Balance<S> {
    router: Router<S>,
}

impl<S: Clone + Send + Sync + 'static> Balance<S> {
    pub fn new<D>(discover: D) -> Self
    where
        D: Discover<Service = S, Error: Into<tower::BoxError>, Key: Hash + Send> + Send + 'static,
    {
        let router = Router::new(discover);

        Balance { router }
    }
}

impl<S, F> Service<F> for Balance<S>
where
    F: ToRoute + IntoRequest<Request: Send> + Send + 'static,
    S: Clone
        + Service<F::Request, Error: Into<tower::BoxError>, Future: Send>
        + Load
        + Routed
        + Send
        + Sync
        + 'static,
    S::Metric: Debug,
{
    type Response = S::Response;
    type Error = tower::BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        MakeService::<&F, F::Request>::poll_ready(&mut self.router, cx)
    }

    fn call(&mut self, req: F) -> Self::Future {
        self.router
            .make_service(&req)
            .and_then(|svc| svc.oneshot(req.into_request()))
            .boxed()
    }
}
