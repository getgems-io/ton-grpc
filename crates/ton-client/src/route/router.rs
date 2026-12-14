use crate::pool::{DiscoveredNodes, Snapshot};
use crate::route::{Error, Route, Routed, ToRoute, choose};
use futures::StreamExt;
use itertools::Either;
use std::future::{Ready, ready};
use std::hash::Hash;
use std::task::{Context, Poll};
use tokio_stream::wrappers::WatchStream;
use ton_tower::IntoRequest;
use tower::balance::p2c::Balance as P2cBalance;
use tower::discover::{Discover, ServiceList};
use tower::{BoxError, Service};

pub struct Router<S> {
    nodes: DiscoveredNodes<S>,
    pending: Vec<S>,
    updates: Option<WatchStream<Snapshot<S>>>,
}

impl<S: Clone> Clone for Router<S> {
    fn clone(&self) -> Self {
        Self {
            nodes: self.nodes.clone(),
            pending: Vec::new(),
            updates: None,
        }
    }
}

impl<S: Clone + Send + Sync + 'static> Router<S> {
    pub fn new<D>(discover: D) -> Self
    where
        D: Discover<Service = S, Error: Into<BoxError>, Key: Hash + Send> + Send + 'static,
    {
        metrics::describe_counter!("ton_router_miss_count", "Count of misses in router");
        metrics::describe_counter!(
            "ton_router_delayed_count",
            "Count of delayed requests in router"
        );

        Self {
            nodes: DiscoveredNodes::new(discover),
            pending: Vec::new(),
            updates: None,
        }
    }

    fn poll_nodes<R>(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), BoxError>>
    where
        S: Service<R, Error: Into<BoxError>>,
    {
        let (snapshot, changed) = self.nodes.snapshot_and_update();
        let nodes = snapshot?;
        let candidates = if changed || self.pending.is_empty() {
            self.pending.clear();
            Either::Left(nodes.iter().cloned())
        } else {
            Either::Right(std::mem::take(&mut self.pending).into_iter())
        };
        let mut last_error = None;
        for mut node in candidates {
            match node.poll_ready(cx) {
                Poll::Ready(Ok(())) => return Poll::Ready(Ok(())),
                Poll::Ready(Err(error)) => last_error = Some(error),
                Poll::Pending => self.pending.push(node),
            }
        }

        if self.pending.is_empty()
            && let Some(error) = last_error
        {
            return Poll::Ready(Err(error.into()));
        }
        Poll::Pending
    }
}

impl<S, R> Service<&R> for Router<S>
where
    R: ToRoute + IntoRequest,
    S: Service<R::Request, Error: Into<BoxError>> + Routed + Clone + Send + Sync + 'static,
{
    type Response = P2cBalance<ServiceList<Vec<S>>, R::Request>;
    type Error = BoxError;
    type Future = Ready<Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        loop {
            if let Poll::Ready(result) = self.poll_nodes::<R::Request>(cx) {
                // Release readiness permits before P2C polls the selected nodes.
                self.pending.clear();
                self.updates = None;
                return Poll::Ready(result);
            }

            let updates = self.updates.get_or_insert_with(|| self.nodes.changes());
            match updates.poll_next_unpin(cx) {
                Poll::Ready(Some(_)) => continue,
                Poll::Ready(None) if self.pending.is_empty() => {
                    return Poll::Ready(Err(Error::RouteUnknown.into()));
                }
                _ => return Poll::Pending,
            }
        }
    }

    fn call(&mut self, req: &R) -> Self::Future {
        let nodes = match self.nodes.snapshot() {
            Ok(nodes) => nodes,
            Err(error) => return ready(Err(error.into())),
        };
        let services = match choose(&req.to_route(), nodes.iter()) {
            Err(Error::RouteUnknown) => {
                metrics::counter!("ton_router_miss_count").increment(1);
                choose(&Route::Latest, nodes.iter())
            }
            Err(Error::RouteNotAvailable) => {
                metrics::counter!("ton_router_delayed_count").increment(1);
                Err(Error::RouteNotAvailable)
            }
            Ok(services) => Ok(services),
        };
        ready(
            services
                .map(|services| P2cBalance::new(ServiceList::new(services)))
                .map_err(Into::into),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route::BlockCriteria;
    use futures::stream;
    use mockall::mock;
    use tokio::sync::mpsc;
    use tokio_stream::wrappers::ReceiverStream;
    use ton_tower::request::GetMasterchainInfo;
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
    async fn discovery_error_reaches_all_router_clones() {
        let discover = stream::iter(vec![Err::<Change<i32, MockService>, BoxError>(
            "discover failed".into(),
        )]);
        let mut router = Router::new(discover);
        let mut other = router.clone();

        let (first, second) = tokio::join!(
            ServiceExt::<&GetMasterchainInfo>::ready(&mut router),
            ServiceExt::<&GetMasterchainInfo>::ready(&mut other),
        );

        assert_eq!(first.err().unwrap().to_string(), "discover failed");
        assert_eq!(second.err().unwrap().to_string(), "discover failed");
    }

    #[tokio::test]
    async fn returns_pending_when_no_services_and_discover_still_active() {
        let discover = stream::pending::<Result<Change<i32, MockService>, BoxError>>();
        let mut router = Router::new(discover);

        let result = futures::poll!(ServiceExt::<&GetMasterchainInfo>::ready(&mut router));

        assert!(result.is_pending());
    }

    #[tokio::test]
    async fn discovery_runs_until_the_last_router_is_dropped() {
        let (tx, rx) = mpsc::channel::<Result<Change<i32, MockService>, BoxError>>(1);
        let router = Router::new(ReceiverStream::new(rx));
        let other = router.clone();
        tx.send(Ok(Change::Remove(1))).await.unwrap();

        drop(router);
        let active = tx.send(Ok(Change::Remove(2))).await;
        drop(other);
        tx.closed().await;

        assert!(active.is_ok());
    }

    #[tokio::test]
    async fn reports_readiness_failure_when_no_node_can_wake_the_router() {
        let (tx, rx) = mpsc::channel(1);
        let discover = ReceiverStream::new(rx).take(1).map(Ok::<_, BoxError>);
        let mut router = Router::new(discover);
        tx.send(Change::Insert(1, failing_node())).await.unwrap();
        tx.closed().await;

        let result = futures::poll!(ServiceExt::<&GetMasterchainInfo>::ready(&mut router));

        assert!(matches!(result, Poll::Ready(Err(e)) if e.to_string() == "node failed"));
    }

    fn failing_node() -> MockService {
        let mut node = MockService::new();
        node.expect_clone().returning(failing_node);
        node.expect_poll_ready()
            .returning(|_| Poll::Ready(Err("node failed".into())));
        node
    }
}
