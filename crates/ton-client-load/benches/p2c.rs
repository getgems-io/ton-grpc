use std::convert::Infallible;
use std::future::{Ready, ready};
use std::hint::black_box;
use std::task::{Context, Poll};
use std::time::Instant;
use ton_client_load::{CSV_HEADER, Sample};
use ton_tower::request::Sync;
use tower::balance::p2c::Balance;
use tower::discover::ServiceList;
use tower::load::Load;
use tower::{Service, ServiceExt};

#[tokio::main(worker_threads = 4)]
async fn main() {
    if !std::env::args().any(|arg| arg == "--bench") {
        return;
    }

    println!("{CSV_HEADER}");
    for n in [1, 8, 32] {
        let nodes = vec![Endpoint; n];
        let make = || Balance::<_, Sync>::new(ServiceList::new(nodes.clone()));
        let mut reused = make();
        reused
            .ready()
            .await
            .unwrap()
            .call(Sync::default())
            .await
            .unwrap();
        for fresh in [false, true] {
            let mut times = Vec::with_capacity(50_000);
            let start = Sample::start();
            for _ in 0..50_000 {
                let before = Instant::now();
                if fresh {
                    make().oneshot(Sync::default()).await.unwrap();
                } else {
                    reused
                        .ready()
                        .await
                        .unwrap()
                        .call(Sync::default())
                        .await
                        .unwrap();
                }
                times.push(before.elapsed().as_nanos() as u64);
            }
            let name = if fresh { "fresh" } else { "reuse" };
            start.report(&format!("{name}-{n}"), times);
        }
    }
}

#[derive(Clone)]
struct Endpoint;

impl Load for Endpoint {
    type Metric = usize;

    fn load(&self) -> usize {
        black_box(0)
    }
}

impl Service<Sync> for Endpoint {
    type Response = ();
    type Error = Infallible;
    type Future = Ready<Result<(), Infallible>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _: Sync) -> Self::Future {
        ready(Ok(()))
    }
}
