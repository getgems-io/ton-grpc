mod request;

use super::connection::ConnectError;
use super::timeout::RouteTimeout;
use futures::FutureExt;
use futures::future::BoxFuture;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_retry::strategy::{FibonacciBackoff, jitter};
use tower::retry::Policy;
use tower::retry::budget::{Budget, TpsBudget};

#[derive(Clone)]
pub struct RetryPolicy {
    // TpsBudget checks the balance and debits it in separate operations.
    // Serialize the transaction across clones, never the retry delay.
    budget: Arc<Mutex<TpsBudget>>,
    backoff: FibonacciBackoff,
}

pub trait Retryable {
    const IS_RETRYABLE: bool;
}

impl RetryPolicy {
    pub fn new(budget: TpsBudget, first_delay_millis: u64, max_delay: Duration) -> Self {
        metrics::describe_counter!(
            "ton_retry_budget_withdraw_success",
            "Number of withdraws that were successful"
        );
        metrics::describe_counter!(
            "ton_retry_budget_withdraw_fail",
            "Number of withdraws that were unsuccessful"
        );

        let retry_strategy = FibonacciBackoff::from_millis(first_delay_millis).max_delay(max_delay);

        Self {
            budget: Arc::new(Mutex::new(budget)),
            backoff: retry_strategy,
        }
    }
}

impl<T, Res> Policy<T, Res, tower::BoxError> for RetryPolicy
where
    T: Clone + Retryable,
{
    type Future = BoxFuture<'static, ()>;

    fn retry(
        &mut self,
        _: &mut T,
        result: &mut Result<Res, tower::BoxError>,
    ) -> Option<Self::Future> {
        if !T::IS_RETRYABLE {
            return None;
        }

        match result {
            Ok(_) => {
                self.budget.lock().unwrap().deposit();

                None
            }
            // Waiting for a route already used the full admission deadline.
            Err(error) if error.is::<RouteTimeout>() => None,
            Err(error) => {
                // A failed attempt can be routed to another node. Replaying a
                // cached failure during backoff would hide it behind a timeout.
                if anyhow::Chain::new(error.as_ref())
                    .filter_map(|cause| cause.downcast_ref::<ConnectError>())
                    .any(|connect| !connect.retryable)
                {
                    return None;
                }

                let request_type: &str = std::any::type_name::<T>();

                let granted = self.budget.lock().unwrap().withdraw();
                if granted {
                    metrics::counter!("ton_retry_budget_withdraw_success", "request_type" => request_type).increment(1);

                    Some({
                        let millis = self.backoff.by_ref().map(jitter).next().unwrap();

                        tokio::time::sleep(millis).boxed()
                    })
                } else {
                    metrics::counter!("ton_retry_budget_withdraw_fail", "request_type" => request_type).increment(1);

                    None
                }
            }
        }
    }

    fn clone_request(&mut self, req: &T) -> Option<T> {
        if T::IS_RETRYABLE {
            Some(req.clone())
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request::Sync;

    #[tokio::test(start_paused = true)]
    async fn concurrent_failures_cannot_spend_the_same_retry_twice() {
        let ttl = Duration::from_secs(1);
        let policies: Vec<_> = (0..256)
            .map(|_| RetryPolicy::new(TpsBudget::new(ttl, 1, 0.0), 1, ttl))
            .collect();
        let barrier = std::sync::Barrier::new(4);
        let handle = tokio::runtime::Handle::current();

        let granted = std::thread::scope(|scope| {
            let worker = || {
                let _guard = handle.enter();
                let mut granted = 0;
                for mut policy in policies.clone() {
                    let mut failure = Err::<(), tower::BoxError>("offline".into());
                    barrier.wait();
                    if policy.retry(&mut Sync::default(), &mut failure).is_some() {
                        granted += 1;
                    }
                }
                granted
            };
            let threads = std::array::from_fn::<_, 4, _>(|_| scope.spawn(worker));
            threads
                .into_iter()
                .map(|t| t.join().unwrap())
                .sum::<usize>()
        });

        assert_eq!(granted, policies.len());
    }

    #[tokio::test(start_paused = true)]
    async fn clones_share_reserve_success_deposits_and_expiration() {
        let ttl = Duration::from_secs(1);
        let mut policy = RetryPolicy::new(TpsBudget::new(ttl, 1, 0.5), 1, ttl);
        let mut other = policy.clone();
        let mut request = Sync::default();
        let mut failure = Err::<(), tower::BoxError>("offline".into());

        let timed_out = other.retry(
            &mut request,
            &mut Err::<(), tower::BoxError>(RouteTimeout.into()),
        );
        let reserved = policy.retry(&mut request, &mut failure);
        let exhausted = other.retry(&mut request, &mut failure);
        policy.retry(&mut request, &mut Ok(()));
        let insufficient = other.retry(&mut request, &mut failure);
        policy.retry(&mut request, &mut Ok(()));
        let earned = other.retry(&mut request, &mut failure);
        tokio::time::advance(ttl * 2).await;
        let restored = other.retry(&mut request, &mut failure);

        assert!(timed_out.is_none());
        assert!(reserved.is_some());
        assert!(exhausted.is_none());
        assert!(insufficient.is_none());
        assert!(earned.is_some());
        assert!(restored.is_some());
    }
}
