mod request;

use super::shared::SharedError;
use futures::FutureExt;
use futures::future::BoxFuture;
use std::sync::Arc;
use std::time::Duration;
use tokio_retry::strategy::{FibonacciBackoff, jitter};
use tower::retry::Policy;
use tower::retry::budget::{Budget, TpsBudget};

#[derive(Clone)]
pub struct RetryPolicy {
    budget: Arc<TpsBudget>,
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
            budget: Arc::new(budget),
            backoff: retry_strategy,
        }
    }
}

impl<T, Res, E> Policy<T, Res, SharedError<E>> for RetryPolicy
where
    T: Clone + Retryable,
{
    type Future = BoxFuture<'static, ()>;

    fn retry(
        &mut self,
        _: &mut T,
        result: &mut Result<Res, SharedError<E>>,
    ) -> Option<Self::Future> {
        if !T::IS_RETRYABLE {
            return None;
        }

        match result {
            Ok(_) => {
                self.budget.deposit();

                None
            }
            Err(SharedError::Closed | SharedError::Readiness(_)) => None,
            Err(SharedError::Service(_)) => {
                let request_type: &str = std::any::type_name::<T>();

                if self.budget.withdraw() {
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
    use crate::request::GetMasterchainInfo;
    use crate::service::shared::SharedLayer;
    use std::future::{Ready, ready};
    use std::task::{Context, Poll};
    use tower::retry::RetryLayer;
    use tower::{Service, ServiceBuilder, ServiceExt, service_fn};

    #[tokio::test]
    async fn dispatch_readiness_failure_keeps_the_original_cause() {
        let client = ServiceBuilder::new()
            .layer(RetryLayer::new(policy()))
            .layer(SharedLayer)
            .service(FailsOnRecheck { checked: false });

        let error = client
            .oneshot(GetMasterchainInfo::default())
            .await
            .unwrap_err();

        assert_eq!(error, SharedError::Readiness("discovery stopped"));
    }

    #[tokio::test]
    async fn closed_service_is_not_retried() {
        let mut policy = policy();
        let mut request = GetMasterchainInfo::default();
        let mut result: Result<(), SharedError<()>> = Err(SharedError::Closed);

        let retry = policy.retry(&mut request, &mut result);

        assert!(retry.is_none());
    }

    #[tokio::test]
    async fn transient_response_failure_is_retried() {
        let mut replies = [Err("temporary"), Ok(())].into_iter();
        let client = ServiceBuilder::new()
            .layer(RetryLayer::new(policy()))
            .layer(SharedLayer)
            .service(service_fn(move |_| ready(replies.next().unwrap())));

        let result = client.oneshot(GetMasterchainInfo::default()).await;

        assert_eq!(result, Ok(()));
    }

    fn policy() -> RetryPolicy {
        let budget = TpsBudget::new(Duration::from_secs(10), 10, 0.1);
        RetryPolicy::new(budget, 1, Duration::from_secs(4))
    }

    struct FailsOnRecheck {
        checked: bool,
    }

    impl Service<GetMasterchainInfo> for FailsOnRecheck {
        type Response = ();
        type Error = &'static str;
        type Future = Ready<Result<(), Self::Error>>;

        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            if self.checked {
                return Poll::Ready(Err("discovery stopped"));
            }
            self.checked = true;
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, _: GetMasterchainInfo) -> Self::Future {
            unreachable!("readiness failed before dispatch")
        }
    }
}
