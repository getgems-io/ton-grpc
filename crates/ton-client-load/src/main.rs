mod transport;

use rustix::time::{ClockId, clock_gettime};
use std::convert::Infallible;
use std::future::{Ready, ready};
use std::hint::black_box;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use ton_client::{ConfigSource, TonClientBuilder};
use ton_config::{LiteServer, LiteServerId, TonConfig};
use ton_tower::request::Sync;
use tower::balance::p2c::Balance;
use tower::discover::ServiceList;
use tower::load::Load;
use tower::{Service, ServiceExt, service_fn};

const CLIENTS: usize = 32;
const NODES: usize = 8;

#[tokio::main(worker_threads = 4)]
async fn main() {
    println!("scenario,requests,rps,cpu_pct,cpu_ns_per_request,p95_ns,p99_ns");
    let config = TonConfig {
        liteservers: (0..NODES)
            .map(|id| {
                LiteServer::new(
                    LiteServerId {
                        key: id.to_string(),
                    },
                    "127.0.0.1:1".parse().unwrap(),
                )
            })
            .collect(),
        ..Default::default()
    };
    let latency = Arc::new(AtomicU64::default());
    let control = latency.clone();
    let factory = service_fn(move |config: TonConfig| {
        let delay = control.clone();
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            Ok::<_, Infallible>(transport::Local {
                primary: config.liteservers[0].id.key == "0",
                delay,
            })
        })
    });
    let client =
        TonClientBuilder::with_factory_and_source(factory, ConfigSource::Config { config })
            .build()
            .unwrap();

    for (scenario, count, concurrency, delay_ms) in [
        ("cold", 1, CLIENTS, 0),
        ("warmup", 256, CLIENTS, 0),
        ("serial", 100_000, 1, 0),
        ("parallel", 8192, CLIENTS, 0),
        ("healthy", 256, CLIENTS, 1),
        ("degraded", 256, CLIENTS, 10),
        ("recovered", 256, CLIENTS, 1),
    ] {
        latency.store(delay_ms, Ordering::Relaxed);
        let start = Sample::start();
        let mut tasks = Vec::new();
        for _ in 0..concurrency {
            tasks.push(tokio::spawn(run_client(client.clone(), count)));
        }
        let mut times = Vec::with_capacity(count * concurrency);
        for task in tasks {
            times.extend(task.await.unwrap());
        }
        start.report(scenario, times);
    }
    drop(client);

    for n in [1, NODES, 32] {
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

async fn run_client<S: ton_client::RequestHandler<Sync>>(
    mut client: ton_client::Client<S>,
    count: usize,
) -> Vec<u64> {
    let mut times = Vec::with_capacity(count);
    for _ in 0..count {
        let before = Instant::now();
        black_box(client.sync().await.unwrap());
        times.push(before.elapsed().as_nanos() as u64);
    }
    times
}

struct Sample {
    wall: Instant,
    cpu: Duration,
}

impl Sample {
    fn start() -> Self {
        Self {
            wall: Instant::now(),
            cpu: cpu_time(),
        }
    }

    fn report(self, name: &str, mut times: Vec<u64>) {
        let wall = self.wall.elapsed().as_secs_f64();
        let cpu = (cpu_time() - self.cpu).as_secs_f64();
        let n = times.len();
        times.sort_unstable();
        let percentile = |p: usize| times[(n * p).div_ceil(100) - 1];
        println!(
            "{name},{n},{:.0},{:.1},{:.0},{},{}",
            n as f64 / wall,
            cpu * 100.0 / wall,
            cpu * 1e9 / n as f64,
            percentile(95),
            percentile(99)
        );
    }
}

fn cpu_time() -> Duration {
    clock_gettime(ClockId::ProcessCPUTime).try_into().unwrap()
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
