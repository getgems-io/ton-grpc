//! Run with `moonx ton-tower:bench`. All clients issue closed-loop requests to one SharedService.
//! `ready` replies immediately. `yield` yields once after dispatch. `limit=1` wraps the yielding
//! service in a one-permit ConcurrencyLimit, so competing clones must also wait for readiness.
//! Throughput covers the first client start through the last response. Latency percentiles pool
//! sampled calls across measured rounds, including readiness and response time.

use std::convert::Infallible;
use std::future::ready;
use std::hint::black_box;
use std::sync::Arc;
use std::thread::available_parallelism;
use std::time::{Duration, Instant};
use tokio::runtime::Builder;
use tokio::sync::Barrier;
use tokio::task::{JoinSet, yield_now};
use tokio::time::timeout;
use ton_tower::service::shared::SharedService;
use tower::limit::ConcurrencyLimit;
use tower::{Service, ServiceExt, service_fn};

const ROUNDS: usize = 7;
const REQUESTS: usize = 524_288;
const LIMITED_REQUESTS: usize = 8_192;
const SAMPLE_EVERY: usize = 31;
const ROUND_TIMEOUT: Duration = Duration::from_secs(5);

fn main() {
    println!("One warm-up, {ROUNDS} measured rounds. Latency sampled every {SAMPLE_EVERY} calls.");
    println!("workload   workers clients calls/round    median req/s     p50 ns     p99 ns");

    let immediate = benchmark("ready", REQUESTS, || service_fn(|n| ready(Ok(n))));
    let yielding = benchmark("yield", REQUESTS, || service_fn(yielding_response));
    let limited = benchmark("limit=1", LIMITED_REQUESTS, || {
        ConcurrencyLimit::new(service_fn(yielding_response), 1)
    });

    if !(immediate && yielding && limited) {
        std::process::exit(1);
    }
}

async fn yielding_response(request: usize) -> Result<usize, Infallible> {
    yield_now().await;
    Ok(request)
}

fn benchmark<S>(name: &str, requests: usize, make_service: impl Fn() -> S) -> bool
where
    S: Service<usize, Response = usize, Error = Infallible> + Send + 'static,
    S::Future: Send,
{
    let cpus = available_parallelism().unwrap().get();
    let mut complete = true;
    for workers in [1, 2, 4, 8].into_iter().filter(|&n| n <= cpus) {
        let runtime = Builder::new_multi_thread()
            .worker_threads(workers)
            .enable_time()
            .build()
            .unwrap();
        for clients in [workers, 32] {
            let shared = SharedService::new(make_service());
            complete &= measure(name, workers, clients, requests, || {
                runtime.block_on(run_round(&shared, clients, requests))
            });
        }
    }
    complete
}

fn measure(
    name: &str,
    workers: usize,
    clients: usize,
    requests: usize,
    mut run: impl FnMut() -> Result<(Duration, Vec<Duration>), usize>,
) -> bool {
    let mut elapsed = Vec::with_capacity(ROUNDS);
    let mut latencies = Vec::new();
    for round in 0..=ROUNDS {
        match run() {
            Ok((duration, samples)) if round > 0 => {
                elapsed.push(duration);
                latencies.extend(samples);
            }
            Ok(_) => {}
            Err(finished) => {
                println!(
                    "{name:<10} {workers:>7} {clients:>7} {requests:>11}    TIMEOUT {finished}/{clients} clients finished in {ROUND_TIMEOUT:?}"
                );
                return false;
            }
        }
    }

    elapsed.sort_unstable();
    latencies.sort_unstable();
    let rate = requests as f64 / elapsed[ROUNDS / 2].as_secs_f64();
    let p50 = latencies[latencies.len().div_ceil(2) - 1].as_nanos();
    let p99 = latencies[(99 * latencies.len()).div_ceil(100) - 1].as_nanos();
    println!(
        "{name:<10} {workers:>7} {clients:>7} {requests:>11} {rate:>15.0} {p50:>10} {p99:>10}"
    );
    true
}

async fn run_round<S>(
    shared: &SharedService<S>,
    clients: usize,
    requests: usize,
) -> Result<(Duration, Vec<Duration>), usize>
where
    S: Service<usize, Response = usize, Error = Infallible> + Send + 'static,
    S::Future: Send,
{
    let start = Arc::new(Barrier::new(clients));
    let mut tasks = JoinSet::new();
    for id in 0..clients {
        let service = shared.clone();
        let start = start.clone();
        let count = requests / clients + usize::from(id < requests % clients);
        tasks.spawn(async move {
            let mut latencies = Vec::with_capacity(count.div_ceil(SAMPLE_EVERY));
            start.wait().await;
            let began = Instant::now();
            for i in 0..count {
                // An always-ready service can otherwise run a client's entire batch in one poll.
                if i != 0 && i.is_multiple_of(64) {
                    yield_now().await;
                }
                let sample = (i + id).is_multiple_of(SAMPLE_EVERY).then(Instant::now);
                black_box(service.clone().oneshot(black_box(i)).await.unwrap());
                if let Some(sent) = sample {
                    latencies.push(sent.elapsed());
                }
            }
            (began, Instant::now(), latencies)
        });
    }

    let mut finished = Vec::with_capacity(clients);
    let collect = async {
        while let Some(result) = tasks.join_next().await {
            finished.push(result.unwrap());
        }
    };
    if timeout(ROUND_TIMEOUT, collect).await.is_err() {
        tasks.shutdown().await;
        return Err(finished.len());
    }

    let first = finished.iter().map(|(start, _, _)| *start).min().unwrap();
    let last = finished.iter().map(|(_, end, _)| *end).max().unwrap();
    let samples = finished
        .into_iter()
        .flat_map(|(_, _, samples)| samples)
        .collect();
    Ok((last - first, samples))
}
