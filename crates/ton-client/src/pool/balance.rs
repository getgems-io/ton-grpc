use super::discover::{DiscoveredNodes, Snapshot};
use crate::route::{Error, Routed, Router, ToRoute};
use futures::StreamExt;
use itertools::Either;
use std::fmt::Debug;
use std::future::Future;
use std::hash::Hash;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio_stream::wrappers::WatchStream;
use ton_tower::IntoRequest;
use tower::balance::p2c::Balance as P2cBalance;
use tower::discover::{Discover, ServiceList};
use tower::load::Load;
use tower::{BoxError, Service, ServiceExt};

pub struct Balance<S> {
    nodes: DiscoveredNodes<S>,
    pending: Vec<S>,
    updates: Option<WatchStream<Snapshot<S>>>,
}

impl<S: Clone> Clone for Balance<S> {
    fn clone(&self) -> Self {
        Self {
            nodes: self.nodes.clone(),
            pending: Vec::new(),
            updates: None,
        }
    }
}

impl<S: Clone + Send + Sync + 'static> Balance<S> {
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

impl<S, F> Service<F> for Balance<S>
where
    F: ToRoute + IntoRequest<Request: Send> + Send + 'static,
    S: Clone
        + Service<F::Request, Error: Into<BoxError>, Future: Send>
        + Load
        + Routed
        + Send
        + Sync
        + 'static,
    S::Metric: Debug,
{
    type Response = S::Response;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        loop {
            if let Poll::Ready(result) = self.poll_nodes::<F::Request>(cx) {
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

    fn call(&mut self, req: F) -> Self::Future {
        let services = self
            .nodes
            .snapshot()
            .map_err(BoxError::from)
            .and_then(|nodes| Router::new(nodes).route(req.to_route()).map_err(Into::into));

        Box::pin(async move {
            P2cBalance::new(ServiceList::new(services?))
                .oneshot(req.into_request())
                .await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route::BlockCriteria;
    use futures::stream;
    use mockall::mock;
    use std::future::{Ready, ready};
    use tokio::sync::{mpsc, watch};
    use tokio_stream::wrappers::ReceiverStream;
    use ton_tower::request::GetMasterchainInfo;
    use tower::discover::Change;

    #[tokio::test]
    async fn each_call_uses_the_latest_node_at_dispatch() {
        let (_, first) = watch::channel(20);
        let (advance, second) = watch::channel(19);
        let mut pool = Balance::new(ServiceList::new([
            node("first", first),
            node("second", second),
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
        let discover = stream::iter(vec![Err::<Change<i32, MockService>, BoxError>(
            "discover failed".into(),
        )]);
        let mut pool = Balance::new(discover);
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
        let discover = stream::pending::<Result<Change<i32, MockService>, BoxError>>();
        let mut pool = Balance::new(discover);

        let result = futures::poll!(ServiceExt::<GetMasterchainInfo>::ready(&mut pool));

        assert!(result.is_pending());
    }

    #[tokio::test]
    async fn discovery_runs_until_the_last_pool_is_dropped() {
        let (tx, rx) = mpsc::channel::<Result<Change<i32, MockService>, BoxError>>(1);
        let pool = Balance::new(ReceiverStream::new(rx));
        let other = pool.clone();
        tx.send(Ok(Change::Remove(1))).await.unwrap();

        drop(pool);
        let active = tx.send(Ok(Change::Remove(2))).await;
        drop(other);
        tx.closed().await;

        assert!(active.is_ok());
    }

    #[tokio::test]
    async fn reports_readiness_failure_when_no_node_can_wake_the_pool() {
        let (tx, rx) = mpsc::channel(1);
        let discover = ReceiverStream::new(rx).take(1).map(Ok::<_, BoxError>);
        let mut pool = Balance::new(discover);
        tx.send(Change::Insert(1, failing_node())).await.unwrap();
        tx.closed().await;

        let result = futures::poll!(ServiceExt::<GetMasterchainInfo>::ready(&mut pool));

        assert!(matches!(result, Poll::Ready(Err(e)) if e.to_string() == "node failed"));
    }

    mock! {
        Service {}

        impl Clone for Service {
            fn clone(&self) -> Self;
        }

        impl Service<GetMasterchainInfo> for Service {
            type Response = &'static str;
            type Error = BoxError;
            type Future = Ready<Result<&'static str, BoxError>>;

            fn poll_ready<'a>(&mut self, _cx: &mut Context<'a>) -> Poll<Result<(), BoxError>>;
            fn call(&mut self, _req: GetMasterchainInfo) -> Ready<Result<&'static str, BoxError>>;
        }

        impl Load for Service {
            type Metric = usize;

            fn load(&self) -> usize;
        }

        impl Routed for Service {
            fn contains(&self, _chain: &i32, _criteria: &BlockCriteria) -> bool;
            fn contains_not_available(&self, _chain: &i32, _criteria: &BlockCriteria) -> bool;
            fn last_seqno(&self) -> Option<i32>;
        }
    }

    fn node(name: &'static str, seqno: watch::Receiver<i32>) -> MockService {
        let mut service = MockService::new();
        let updates = seqno.clone();
        service
            .expect_clone()
            .returning(move || node(name, updates.clone()));
        service
            .expect_last_seqno()
            .returning(move || Some(*seqno.borrow()));
        service
            .expect_poll_ready()
            .returning(|_| Poll::Ready(Ok(())));
        service.expect_call().returning(move |_| ready(Ok(name)));
        service
    }

    fn failing_node() -> MockService {
        let mut node = MockService::new();
        node.expect_clone().returning(failing_node);
        node.expect_poll_ready()
            .returning(|_| Poll::Ready(Err("node failed".into())));
        node
    }
}
