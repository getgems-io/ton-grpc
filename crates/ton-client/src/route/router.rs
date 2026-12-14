use crate::ToRoute;
use crate::route::Route;
use crate::route::{Error, Routed, choose};
use std::collections::HashMap;
use std::future::{Ready, ready};
use std::hash::Hash;
use std::pin::Pin;
use std::task::{Context, Poll};
use ton_tower::IntoRequest;
use tower::balance::p2c::Balance as P2cBalance;
use tower::discover::{Change, Discover, ServiceList};
use tower::{BoxError, Service};

pub struct Router<S, D>
where
    D: Discover<Service = S>,
    D::Key: Hash,
{
    discover: Option<D>,
    services: HashMap<D::Key, S>,
}

impl<S, D> Router<S, D>
where
    D: Discover<Service = S> + Unpin,
    D::Key: Hash,
    D::Error: Into<BoxError>,
{
    pub fn new(discover: D) -> Self {
        metrics::describe_counter!("ton_router_miss_count", "Count of misses in router");
        metrics::describe_counter!(
            "ton_router_fallback_hit_count",
            "Count of fallback request hits in router"
        );
        metrics::describe_counter!(
            "ton_router_delayed_count",
            "Count of delayed requests in router"
        );
        metrics::describe_counter!(
            "ton_router_delayed_hit_count",
            "Count of delayed request hits in router"
        );
        metrics::describe_counter!(
            "ton_router_delayed_miss_count",
            "Count of delayed request misses in router"
        );

        Self {
            discover: Some(discover),
            services: Default::default(),
        }
    }

    fn update_pending_from_discover(&mut self, cx: &mut Context<'_>) -> Result<(), BoxError> {
        while let Some(discover) = &mut self.discover {
            let Poll::Ready(change) = Pin::new(discover).poll_discover(cx) else {
                break;
            };
            match change {
                None => self.discover = None,
                Some(Ok(Change::Remove(key))) => {
                    self.services.remove(&key);
                }
                Some(Ok(Change::Insert(key, svc))) => {
                    self.services.insert(key, svc);
                }
                Some(Err(error)) => {
                    let error = error.into();
                    if self.services.is_empty() {
                        return Err(error);
                    }
                    tracing::warn!(%error, "discovery failed, keeping existing services");
                }
            }
        }
        Ok(())
    }
}

impl<S, D, R> Service<&R> for Router<S, D>
where
    R: ToRoute + IntoRequest,
    S: Service<R::Request, Error: Into<BoxError>> + Routed + Clone,
    D: Discover<Service = S, Error: Into<BoxError>> + Unpin,
    D::Key: Hash,
{
    type Response = P2cBalance<ServiceList<Vec<S>>, R::Request>;
    type Error = BoxError;
    type Future = Ready<Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.update_pending_from_discover(cx)?;

        let mut ready = false;
        let mut failure = None;
        self.services.retain(|_, service| {
            if ready {
                return true;
            }
            match service.poll_ready(cx) {
                Poll::Ready(Ok(())) => ready = true,
                Poll::Ready(Err(error)) => {
                    failure = Some(error.into());
                    return false;
                }
                Poll::Pending => {}
            }
            true
        });

        if ready {
            Poll::Ready(Ok(()))
        } else if self.services.is_empty() && self.discover.is_none() {
            let error = failure.unwrap_or_else(|| "discovery ended without any services".into());
            Poll::Ready(Err(error))
        } else {
            Poll::Pending
        }
    }

    fn call(&mut self, req: &R) -> Self::Future {
        ready(match choose(&req.to_route(), self.services.values()) {
            Ok(services) => Ok(P2cBalance::new(ServiceList::new(services))),
            Err(Error::RouteUnknown) => {
                metrics::counter!("ton_router_miss_count").increment(1);

                choose(&Route::Latest, self.services.values())
                    .map(|services| P2cBalance::new(ServiceList::new(services)))
                    .map_err(Into::into)
            }
            Err(Error::RouteNotAvailable) => {
                metrics::counter!("ton_router_delayed_count").increment(1);

                Err(Error::RouteNotAvailable.into())
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route::BlockCriteria;
    use futures::{FutureExt, StreamExt, stream};
    use mockall::mock;
    use tokio::sync::mpsc;
    use tokio_stream::wrappers::ReceiverStream;
    use ton_tower::request::GetMasterchainInfo;
    use ton_tower::service::shared::SharedService;
    use tower::ServiceExt;
    use tower::discover::Change;

    mock! {
        Service {}

        impl Clone for Service {
            fn clone(&self) -> Self;
        }

        impl Service<GetMasterchainInfo> for Service {
            type Response = ();
            type Error = BoxError;
            type Future = Ready<Result<(), BoxError>>;

            fn poll_ready<'a>(&mut self, _cx: &mut Context<'a>) -> Poll<Result<(), BoxError>>;
            fn call(&mut self, _req: GetMasterchainInfo) -> Ready<Result<(), BoxError>>;
        }

        impl Routed for Service {
            fn contains(&self, _chain: &i32, _criteria: &BlockCriteria) -> bool;
            fn contains_not_available(&self, _chain: &i32, _criteria: &BlockCriteria) -> bool;
            fn last_seqno(&self) -> Option<i32>;
        }
    }

    #[tokio::test]
    async fn returns_error_when_discover_errors_and_no_services() {
        let discover = stream::iter(vec![Err::<Change<i32, MockService>, BoxError>(
            "discover failed".into(),
        )]);
        let mut router: Router<MockService, _> = Router::new(discover);

        let error = ServiceExt::<&GetMasterchainInfo>::ready(&mut router)
            .await
            .err()
            .unwrap();

        assert!(error.to_string().contains("discover failed"));
    }

    #[tokio::test]
    async fn keeps_routing_across_clones_when_discovery_fails_after_startup() {
        let mut service = MockService::new();
        service
            .expect_poll_ready()
            .returning(|_| Poll::Ready(Ok(())));
        service.expect_last_seqno().return_const(Some(42));
        service.expect_clone().returning(MockService::new);
        let (tx, rx) = mpsc::channel::<Result<_, BoxError>>(1);
        let router = SharedService::new(Router::new(ReceiverStream::new(rx)));
        let request = GetMasterchainInfo::default();
        tx.send(Ok(Change::Insert(1, service))).await.unwrap();
        router.clone().oneshot(&request).await.unwrap();

        tx.send(Err("discover failed".into())).await.unwrap();
        drop(tx);
        let first = router.clone().oneshot(&request).await;
        let second = router.oneshot(&request).await;

        assert!(first.is_ok());
        assert!(second.is_ok());
    }

    #[test]
    fn applies_removals_after_a_discovery_error() {
        let discover = stream::iter([
            Ok(Change::Insert(1, MockService::new())),
            Err::<_, BoxError>("discover failed".into()),
            Ok(Change::Remove(1)),
        ])
        .chain(stream::pending());
        let mut router = Router::new(discover);

        let ready = ServiceExt::<&GetMasterchainInfo>::ready(&mut router).now_or_never();

        assert!(ready.is_none());
    }

    #[test]
    fn returns_pending_when_no_services_and_discover_still_active() {
        let discover = stream::pending::<Result<Change<i32, MockService>, BoxError>>();
        let mut router = Router::new(discover);

        let ready = ServiceExt::<&GetMasterchainInfo>::ready(&mut router).now_or_never();

        assert!(ready.is_none());
    }

    #[test]
    fn fails_when_discovery_ends_without_services() {
        let discover = stream::empty::<Result<Change<i32, MockService>, BoxError>>();
        let mut router = Router::new(discover);

        let ready = ServiceExt::<&GetMasterchainInfo>::ready(&mut router).now_or_never();

        assert!(matches!(ready, Some(Err(_))));
    }

    #[test]
    fn forwards_failure_of_last_service_after_discovery_ends() {
        let mut service = MockService::new();
        service
            .expect_poll_ready()
            .once()
            .returning(|_| Poll::Ready(Err("closed".into())));
        let discover = stream::iter([Ok::<_, BoxError>(Change::Insert(1, service))]);
        let mut router = Router::new(discover);

        let ready = ServiceExt::<&GetMasterchainInfo>::ready(&mut router).now_or_never();

        assert!(matches!(ready, Some(Err(e)) if e.to_string() == "closed"));
    }
}
