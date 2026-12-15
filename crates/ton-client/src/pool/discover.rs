use async_stream::try_stream;
use futures::stream::BoxStream;
use futures::{Stream, StreamExt};
use std::collections::{HashMap, HashSet};
use std::convert::identity;
use std::fmt::Debug;
use std::future::poll_fn;
use std::hash::Hash;
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::sync::watch;
use tokio_stream::wrappers::WatchStream;
use ton_config::{LiteServer, LiteServerId, TonConfig};
use ton_tower::actor::{AbortOnDropHandle, Actor};
use tower::BoxError;
use tower::discover::{Change, Discover};

#[derive(Debug, thiserror::Error)]
pub enum LiteServerDiscoverError {
    #[error("failed to load initial config: {0}")]
    InitialConfig(#[source] anyhow::Error),
}

pub struct LiteServerDiscoverHandle {
    changes: BoxStream<'static, Result<Change<LiteServerId, TonConfig>, LiteServerDiscoverError>>,
}

impl LiteServerDiscoverHandle {
    pub fn new<S, E>(stream: S) -> Self
    where
        E: Into<anyhow::Error> + Debug + Send + 'static,
        S: Stream<Item = Result<TonConfig, E>> + Send + 'static,
    {
        let changes = try_stream! {
            let mut state: Option<HashSet<LiteServer>> = None;
            for await item in stream {
                let config = match item {
                    Ok(config) => config,
                    Err(e) if state.is_none() => {
                        Err(LiteServerDiscoverError::InitialConfig(e.into()))?
                    }
                    Err(e) => {
                        tracing::error!("discover new config error: {:?}", e);
                        continue;
                    }
                };

                let current: HashSet<_> = config.liteservers.iter().cloned().collect();
                let previous = state.take().unwrap_or_default();
                tracing::info!("discovered {} liteservers", current.len());

                for server in previous.difference(&current) {
                    tracing::info!("remove {:?}", server.id());
                    yield Change::Remove(server.id.clone());
                }
                for server in current.difference(&previous) {
                    tracing::info!("insert {:?}", server.id());
                    yield Change::Insert(server.id.clone(), config.with_liteserver(server.clone()));
                }
                state = Some(current);
            }
        };

        Self {
            changes: changes.boxed(),
        }
    }
}

impl Stream for LiteServerDiscoverHandle {
    type Item = Result<Change<LiteServerId, TonConfig>, LiteServerDiscoverError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.changes.as_mut().poll_next(cx)
    }
}

type SharedError = Arc<dyn std::error::Error + Send + Sync>;
type Initializer<S> = fn(&mut S, &mut Context<'_>) -> Result<Poll<()>, SharedError>;

#[derive(Clone)]
struct Snapshot<S> {
    // Once a node has been ready, even retries on other clones use the route
    // deadline to wait for an empty pool to recover.
    initialized: bool,
    nodes: Result<Arc<[S]>, SharedError>,
}

#[derive(Clone)]
pub(crate) enum Nodes<S> {
    Fixed(Arc<[S]>),
    Live(DiscoveredNodes<S>),
}

impl<S> Nodes<S> {
    /// Only a live source can be temporarily empty between snapshots.
    pub(crate) fn snapshot(&self) -> Result<Option<Arc<[S]>>, crate::route::Error> {
        match self {
            Self::Fixed(nodes) => Ok(Some(nodes.clone())),
            Self::Live(source) => {
                let nodes = source.snapshot().map_err(crate::route::Error::Discovery)?;
                Ok((!nodes.is_empty()).then_some(nodes))
            }
        }
    }
}

impl<S: Clone + Send + Sync + 'static> Nodes<S> {
    pub(crate) fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        match self {
            Self::Fixed(_) => Poll::Ready(Ok(())),
            Self::Live(nodes) => nodes.poll_ready(cx),
        }
    }

    pub(crate) async fn changed(&mut self) -> Option<()> {
        match self {
            Self::Fixed(_) => None,
            Self::Live(nodes) => nodes.rx.changed().await.ok(),
        }
    }
}

pub(crate) struct DiscoveredNodes<S> {
    rx: watch::Receiver<Snapshot<S>>,
    waiter: Option<WatchStream<Snapshot<S>>>,
    _handle: Arc<AbortOnDropHandle<()>>,
}

impl<S> Clone for DiscoveredNodes<S> {
    fn clone(&self) -> Self {
        // Each attempt reads the current snapshot before waiting for later versions.
        let mut rx = self.rx.clone();
        rx.mark_unchanged();
        Self {
            rx,
            waiter: None,
            _handle: self._handle.clone(),
        }
    }
}

impl<S> DiscoveredNodes<S> {
    fn snapshot(&self) -> Result<Arc<[S]>, SharedError> {
        self.rx.borrow().nodes.clone()
    }
}

impl<S: Clone + Send + Sync + 'static> DiscoveredNodes<S> {
    pub(crate) fn new<D>(discover: D) -> Self
    where
        D: Discover<Service = S, Error: Into<BoxError>, Key: Hash + Send> + Send + 'static,
    {
        Self::with_initializer(discover, |_, _| Ok(Poll::Ready(())), identity)
    }

    pub(crate) fn with_initializer<D>(
        discover: D,
        initialize: Initializer<D::Service>,
        finish: fn(D::Service) -> S,
    ) -> Self
    where
        D: Discover<Service: Send, Error: Into<BoxError>, Key: Hash + Send> + Send + 'static,
    {
        let (tx, rx) = watch::channel(Snapshot {
            initialized: false,
            nodes: Ok(Arc::from([])),
        });
        let handle = LiteServerDiscoverActor {
            discover,
            tx,
            initialize,
            finish,
        }
        .spawn_cancellable();

        Self {
            rx,
            waiter: None,
            _handle: Arc::new(handle),
        }
    }

    pub(crate) fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        loop {
            let snapshot = self.rx.borrow_and_update();
            snapshot.nodes.as_ref().map_err(Arc::clone)?;
            if snapshot.initialized {
                self.waiter = None;
                return Poll::Ready(Ok(()));
            }
            drop(snapshot);
            let waiter = self
                .waiter
                .get_or_insert_with(|| WatchStream::from_changes(self.rx.clone()));
            if std::task::ready!(waiter.poll_next_unpin(cx)).is_none() {
                return Poll::Ready(Err(crate::route::Error::RouteUnknown.into()));
            }
        }
    }

    #[cfg(test)]
    fn changes(&self) -> impl Stream<Item = Result<Arc<[S]>, SharedError>> + use<S> {
        WatchStream::from_changes(self.rx.clone()).map(|snapshot| snapshot.nodes)
    }
}

struct LiteServerDiscoverActor<D: Discover, S> {
    discover: D,
    initialize: Initializer<D::Service>,
    finish: fn(D::Service) -> S,
    tx: watch::Sender<Snapshot<S>>,
}

impl<D, S> Actor for LiteServerDiscoverActor<D, S>
where
    D: Discover<Error: Into<BoxError>, Key: Hash + Send> + Send + 'static,
    D::Service: Send,
    S: Clone + Send + Sync + 'static,
{
    type Output = ();

    async fn run(self) {
        let mut discover = pin!(self.discover);
        let mut pending = HashMap::new();
        let mut ready = HashMap::new();
        let mut closed = false;
        let mut initialized = false;
        let mut publish = |nodes: Result<Arc<[S]>, SharedError>| {
            initialized |= nodes.as_ref().is_ok_and(|nodes| !nodes.is_empty());
            let _ = self.tx.send(Snapshot { initialized, nodes });
        };

        poll_fn(|cx| {
            // Apply all immediately available changes before publishing a replacement pool.
            let mut changed = false;
            while !closed {
                match discover.as_mut().poll_discover(cx) {
                    Poll::Ready(Some(Ok(Change::Insert(key, service)))) => {
                        changed |= ready.remove(&key).is_some();
                        pending.insert(key, service);
                    }
                    Poll::Ready(Some(Ok(Change::Remove(key)))) => {
                        pending.remove(&key);
                        changed |= ready.remove(&key).is_some();
                    }
                    Poll::Ready(Some(Err(error))) => {
                        publish(Err(Arc::from(error.into())));
                        return Poll::Ready(());
                    }
                    Poll::Ready(None) => closed = true,
                    Poll::Pending => break,
                }
            }

            // Finite config streams may close before their nodes finish initializing.
            let mut last_error = None;
            let mut initializing = false;
            for (key, node) in pending.extract_if(|_, node| match (self.initialize)(node, cx) {
                Ok(Poll::Ready(())) => true,
                Ok(Poll::Pending) => {
                    initializing = true;
                    false
                }
                Err(error) => {
                    last_error = Some(error);
                    false
                }
            }) {
                ready.insert(key, (self.finish)(node));
                changed = true;
            }
            // Keep failed nodes pending for recovery. A single failed
            // connection must not hide a ready or still initializing peer.
            if ready.is_empty()
                && !initializing
                && let Some(error) = last_error
            {
                publish(Err(error));
            } else if changed || self.tx.borrow().nodes.is_err() {
                publish(Ok(ready.values().cloned().collect()));
            }
            if closed && pending.is_empty() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;
    use futures::{FutureExt, TryStreamExt, stream};
    use std::convert::Infallible;
    use std::net::{Ipv4Addr, SocketAddrV4};
    use std::str::FromStr;
    use tokio::sync::{mpsc, oneshot};
    use tokio_stream::wrappers::ReceiverStream;

    #[tokio::test]
    async fn an_initial_failure_does_not_prevent_later_recovery_or_hide_a_ready_peer() {
        let (recover, first) = oneshot::channel::<()>();
        let (_offline, second) = oneshot::channel::<()>();
        let discover = stream::iter([
            Ok::<_, Infallible>(Change::Insert(1, ("first", first))),
            Ok(Change::Insert(2, ("second", second))),
        ]);
        let nodes = DiscoveredNodes::with_initializer(
            discover,
            |(_, init), cx| match init.poll_unpin(cx) {
                Poll::Pending => Err(Arc::new(std::io::Error::other("offline"))),
                Poll::Ready(_) => Ok(Poll::Ready(())),
            },
            |(name, _)| name,
        );
        let mut updates = nodes.changes();
        let initial = updates.next().await.unwrap();

        recover.send(()).unwrap();
        let recovered = updates.next().await.unwrap();

        assert_eq!(initial.unwrap_err().to_string(), "offline");
        assert_eq!(&*recovered.unwrap(), &["first"]);
    }

    #[tokio::test]
    async fn removing_an_initializing_node_cancels_its_wait() {
        let (start, pending) = oneshot::channel::<()>();
        let (tx, rx) = mpsc::channel(1);
        tx.send(Change::Insert(1, pending.shared())).await.unwrap();
        let discover = ReceiverStream::new(rx).map(Ok::<_, Infallible>);
        let nodes = DiscoveredNodes::with_initializer(
            discover,
            |init, cx| Ok(init.poll_unpin(cx).map(Result::unwrap)),
            identity,
        );

        tx.send(Change::Remove(1)).await.unwrap();
        drop(tx);
        let published = nodes.changes().next().await;

        assert!(published.is_none());
        assert!(start.is_closed());
    }

    #[tokio::test]
    async fn publishing_the_first_initialized_node_wakes_all_waiters() {
        let (start, pending) = oneshot::channel::<()>();
        let discover = stream::iter([Ok::<_, Infallible>(Change::Insert(1, pending.shared()))]);
        let nodes = DiscoveredNodes::with_initializer(
            discover,
            |init, cx| Ok(init.poll_unpin(cx).map(Result::unwrap)),
            identity,
        );
        let mut waiting = [nodes.clone(), nodes]
            .into_iter()
            .map(|mut nodes| async move { poll_fn(|cx| nodes.poll_ready(cx)).await })
            .collect::<stream::FuturesUnordered<_>>();
        let before = futures::poll!(waiting.next());

        start.send(()).unwrap();
        let first = waiting.next().await;
        let second = waiting.next().await;

        assert!(before.is_pending());
        assert!(matches!(first, Some(Ok(()))));
        assert!(matches!(second, Some(Ok(()))));
    }

    #[tokio::test]
    async fn initialization_publishes_only_ready_nodes_even_after_discovery_ends() {
        let (start, pending) = oneshot::channel::<()>();
        let (done, ready) = oneshot::channel::<()>();
        done.send(()).unwrap();
        let discover = stream::iter([
            Ok::<_, Infallible>(Change::Insert(1, ("late", pending.shared()))),
            Ok(Change::Insert(2, ("early", ready.shared()))),
        ]);
        let nodes = DiscoveredNodes::with_initializer(
            discover,
            |(_, init), cx| Ok(init.poll_unpin(cx).map(Result::unwrap)),
            identity,
        );
        let mut updates = nodes.changes();
        let first = updates.next().await.unwrap().unwrap();

        start.send(()).unwrap();
        let second = updates.next().await.unwrap().unwrap();
        let closed = updates.next().await;

        assert_eq!(first.len(), 1);
        assert_eq!(first[0].0, "early");
        assert_eq!(second.len(), 2);
        assert!(closed.is_none());
    }

    #[tokio::test]
    async fn removing_the_last_server_publishes_an_empty_pool() {
        let (tx, rx) = mpsc::channel(1);
        let configs = ReceiverStream::new(rx).map(Ok::<_, Infallible>);
        let nodes = DiscoveredNodes::new(LiteServerDiscoverHandle::new(configs));
        let mut updates = nodes.changes();
        tx.send(config_with(&["a"])).await.unwrap();
        let initial = updates.next().await.unwrap().unwrap();

        tx.send(config_with(&[])).await.unwrap();
        let current = updates.next().await.unwrap().unwrap();

        assert_eq!(initial.len(), 1);
        assert!(current.is_empty());
    }

    #[tokio::test]
    async fn replacing_all_nodes_does_not_publish_an_intermediate_empty_pool() {
        let (replace, start) = oneshot::channel::<DiscoveredNodes<&str>>();
        let (observe, during) = oneshot::channel();
        let discover = async_stream::stream! {
            yield Ok::<_, Infallible>(Change::Insert(1, "old"));
            let nodes = start.await.unwrap();
            yield Ok(Change::Remove(1));
            observe.send(nodes.snapshot().unwrap()).unwrap();
            yield Ok(Change::Insert(2, "new"));
        };
        let nodes = DiscoveredNodes::new(discover);
        let mut updates = nodes.changes();
        updates.next().await.unwrap().unwrap();

        let _ = replace.send(nodes.clone());
        let previous = during.await.unwrap();
        let current = updates.next().await.unwrap().unwrap();

        assert_eq!(&*previous, &["old"]);
        assert_eq!(&*current, &["new"]);
    }

    #[tokio::test]
    async fn adding_a_server_preserves_the_existing_node() {
        let (tx, rx) = mpsc::channel(1);
        let configs = ReceiverStream::new(rx).map(Ok::<_, Infallible>);
        let discover = LiteServerDiscoverHandle::new(configs).map_ok(|change| match change {
            Change::Insert(id, config) => Change::Insert(id, Arc::new(config)),
            Change::Remove(id) => Change::Remove(id),
        });
        let nodes = DiscoveredNodes::new(discover);
        let mut updates = nodes.changes();
        tx.send(config_with(&["a"])).await.unwrap();
        let first = updates.next().await.unwrap().unwrap();

        tx.send(config_with(&["a", "b"])).await.unwrap();
        let current = updates.next().await.unwrap().unwrap();

        assert_eq!(current.len(), 2);
        assert!(current.iter().any(|node| Arc::ptr_eq(node, &first[0])));
    }

    #[tokio::test]
    async fn keeps_the_replacement_node_after_discovery_finishes() {
        let discover = stream::iter([
            Ok::<_, Infallible>(Change::Insert(1, "old")),
            Ok(Change::Insert(1, "new")),
        ]);
        let nodes = DiscoveredNodes::new(discover);
        let mut updates = nodes.changes();

        while updates.next().await.is_some() {}
        let snapshot = nodes.snapshot().unwrap();

        assert_eq!(&*snapshot, &["new"]);
    }

    #[tokio::test]
    async fn ready_config_yields_changes_on_the_first_poll() {
        let mut discover = LiteServerDiscoverHandle::new(snapshots(vec![config_with(&["a"])]));

        let change = futures::poll!(discover.next());

        assert!(matches!(change, Poll::Ready(Some(Ok(Change::Insert(id, _)))) if id.key == "a"));
    }

    #[tokio::test]
    async fn emits_insert_for_each_initial_liteserver() {
        let discover = LiteServerDiscoverHandle::new(snapshots(vec![config_with(&["a", "b"])]));

        let changes = collect(discover).await;

        assert_eq!(changes.len(), 2);
        assert!(matches!(&changes[0], Change::Insert(id, _) if id.key == "a"));
        assert!(matches!(&changes[1], Change::Insert(id, _) if id.key == "b"));
    }

    #[tokio::test]
    async fn emits_nothing_for_empty_config() {
        let discover = LiteServerDiscoverHandle::new(snapshots(vec![config_with(&[])]));

        let changes = collect(discover).await;

        assert!(changes.is_empty());
    }

    #[tokio::test]
    async fn emits_insert_only_for_new_liteserver() {
        let discover = LiteServerDiscoverHandle::new(snapshots(vec![
            config_with(&["a"]),
            config_with(&["a", "b"]),
        ]));

        let changes = collect(discover).await;

        assert_eq!(changes.len(), 2);
        assert!(matches!(&changes[0], Change::Insert(id, _) if id.key == "a"));
        assert!(matches!(&changes[1], Change::Insert(id, _) if id.key == "b"));
    }

    #[tokio::test]
    async fn emits_remove_for_dropped_liteserver() {
        let discover = LiteServerDiscoverHandle::new(snapshots(vec![
            config_with(&["a", "b"]),
            config_with(&["a"]),
        ]));

        let changes = collect(discover).await;

        assert_eq!(changes.len(), 3);
        assert!(matches!(&changes[0], Change::Insert(id, _) if id.key == "a"));
        assert!(matches!(&changes[1], Change::Insert(id, _) if id.key == "b"));
        assert!(matches!(&changes[2], Change::Remove(id) if id.key == "b"));
    }

    #[tokio::test]
    async fn emits_nothing_when_config_is_unchanged() {
        let discover = LiteServerDiscoverHandle::new(snapshots(vec![
            config_with(&["a"]),
            config_with(&["a"]),
        ]));

        let changes = collect(discover).await;

        assert_eq!(changes.len(), 1);
        assert!(matches!(&changes[0], Change::Insert(id, _) if id.key == "a"));
    }

    #[tokio::test]
    async fn ignores_error_after_first_success() {
        let discover = LiteServerDiscoverHandle::new(stream::iter(vec![
            Ok(config_with(&["a"])),
            Err(anyhow!("update failed")),
            Ok(config_with(&["a", "b"])),
        ]));

        let changes = collect(discover).await;

        assert_eq!(changes.len(), 2);
        assert!(matches!(&changes[0], Change::Insert(id, _) if id.key == "a"));
        assert!(matches!(&changes[1], Change::Insert(id, _) if id.key == "b"));
    }

    #[tokio::test]
    async fn initial_config_error_ends_discovery() {
        let mut discover = LiteServerDiscoverHandle::new(stream::iter(vec![
            Err(anyhow!("initial load failed")),
            Ok(config_with(&["a"])),
        ]));

        let LiteServerDiscoverError::InitialConfig(source) =
            discover.next().await.unwrap().unwrap_err();
        let next = discover.next().await;

        assert_eq!(source.to_string(), "initial load failed");
        assert!(next.is_none());
    }

    async fn collect(discover: LiteServerDiscoverHandle) -> Vec<Change<LiteServerId, TonConfig>> {
        let mut changes: Vec<Change<LiteServerId, TonConfig>> =
            discover.map(|change| change.unwrap()).collect().await;

        changes.sort_by_key(|change| match change {
            Change::Insert(id, _) => (0, id.key.clone()),
            Change::Remove(id) => (1, id.key.clone()),
        });

        changes
    }

    fn snapshots(
        configs: Vec<TonConfig>,
    ) -> impl Stream<Item = Result<TonConfig, Infallible>> + Unpin {
        stream::iter(configs.into_iter().map(Ok::<_, Infallible>))
    }

    fn config_with(keys: &[&str]) -> TonConfig {
        let mut config =
            TonConfig::from_str(r#"{"@type":"config.global","liteservers":[]}"#).unwrap();

        config.liteservers = keys.iter().map(|key| liteserver(key)).collect();

        config
    }

    fn liteserver(key: &str) -> LiteServer {
        LiteServer::new(
            LiteServerId { key: key.into() },
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
        )
    }
}
