use crate::actor::Actor;
use std::sync::Arc;
use tokio::sync::watch;
use tower::Service;

/// Each generation has its own reconnect signal. A stale clone cannot
/// invalidate a newer connection.
#[derive(Clone)]
pub(super) struct ReconnectSignal(watch::Sender<Option<Arc<anyhow::Error>>>);

impl ReconnectSignal {
    pub(super) fn is_requested(&self) -> bool {
        self.0.borrow().is_some()
    }

    pub(super) fn request(&self, cause: Arc<anyhow::Error>) {
        let _ = self.0.send(Some(cause));
    }
}

#[derive(Clone)]
pub(super) enum State<S> {
    Connecting,
    Connected(S, ReconnectSignal),
    Failed(Arc<anyhow::Error>, Option<ReconnectSignal>),
}

/// Owns the factory and serializes connection attempts for one node.
pub(crate) struct Reconnect<M: Service<T>, T> {
    factory: M,
    target: T,
    tx: watch::Sender<State<M::Response>>,
}

impl<M: Service<T>, T> Reconnect<M, T> {
    pub(crate) fn new(factory: M, target: T) -> (Self, watch::Receiver<State<M::Response>>) {
        let (tx, rx) = watch::channel(State::Connecting);
        let actor = Self {
            factory,
            target,
            tx,
        };
        (actor, rx)
    }
}

impl<M, T> Actor for Reconnect<M, T>
where
    M: Service<T, Response: Send + Sync, Future: Send> + Send + 'static,
    M::Error: Into<anyhow::Error> + Send,
    T: Clone + Send + 'static,
{
    type Output = ();

    async fn run(mut self) {
        let mut last_error = None;
        loop {
            // Publish the cause during backoff. If the factory is already
            // ready, waiters can proceed directly to the next connection.
            let ready = std::future::poll_fn(|cx| {
                let result = self.factory.poll_ready(cx);
                if result.is_pending()
                    && let Some(error) = last_error.take()
                {
                    self.tx.send_replace(State::Failed(error, None));
                }
                result
            })
            .await;
            if let Err(error) = ready {
                self.tx
                    .send_replace(State::Failed(Arc::new(error.into()), None));
                return;
            }
            self.tx.send_replace(State::Connecting);
            let (tx, mut reason) = watch::channel(None);
            let reconnect = ReconnectSignal(tx);
            let state = match self.factory.call(self.target.clone()).await {
                Ok(service) => State::Connected(service, reconnect),
                Err(error) => State::Failed(Arc::new(error.into()), Some(reconnect)),
            };
            self.tx.send_replace(state);
            if reason.changed().await.is_err() {
                return;
            }
            last_error = reason.borrow().clone();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::convert::Infallible;
    use std::future::ready;
    use tower::service_fn;

    #[tokio::test]
    async fn repeated_reports_from_one_connection_trigger_only_one_reconnect() {
        let mut attempts = 0;
        let factory = service_fn(move |()| {
            attempts += 1;
            ready(Ok::<_, Infallible>(attempts))
        });
        let (actor, state) = Reconnect::new(factory, ());
        let mut task = std::pin::pin!(actor.run());
        let initial = futures::poll!(task.as_mut());
        let State::Connected(1, signal) = state.borrow().clone() else {
            panic!("expected the first connection");
        };
        let error = Arc::new(anyhow::anyhow!("disconnected"));

        signal.request(error.clone());
        signal.request(error.clone());
        let reconnected = futures::poll!(task.as_mut());
        signal.request(error);
        let after_stale_report = futures::poll!(task.as_mut());

        assert!(initial.is_pending());
        assert!(reconnected.is_pending());
        assert!(after_stale_report.is_pending());
        assert!(matches!(&*state.borrow(), State::Connected(2, _)));
    }
}
