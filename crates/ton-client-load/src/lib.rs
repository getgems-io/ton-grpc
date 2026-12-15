//! Shared timing and load generation for the Cargo benchmark targets.
use rustix::time::{ClockId, clock_gettime};
use std::hint::black_box;
use std::time::{Duration, Instant};
use ton_tower::request::Sync;

pub const CLIENTS: usize = 32;
pub const CSV_HEADER: &str = "scenario,requests,rps,cpu_pct,cpu_ns_per_request,p95_ns,p99_ns";

#[cfg(any(feature = "adnl", feature = "tonlibjson"))]
pub mod docker;

// Discovery calls Sync from other tasks. Only count foreground requests.
#[cfg(feature = "docker")]
tokio::task_local! {
    static LOAD_DRIVER: ();
}

pub async fn run_scenario<S: ton_client::RequestHandler<Sync> + Clone + 'static>(
    client: &ton_client::Client<S>,
    scenario: &str,
    count: usize,
    concurrency: usize,
    batch_per_tick: Option<usize>,
) -> anyhow::Result<f64> {
    let start = Sample::start();
    let mut tasks = Vec::with_capacity(concurrency);
    for _ in 0..concurrency {
        let task = run_client(client.clone(), count, batch_per_tick);
        #[cfg(feature = "docker")]
        let task = LOAD_DRIVER.scope((), task);
        tasks.push(tokio::spawn(task));
    }
    let mut times = Vec::with_capacity(count * concurrency);
    for task in tasks {
        times.extend(task.await??);
    }
    Ok(start.report(scenario, times))
}

async fn run_client<S: ton_client::RequestHandler<Sync>>(
    mut client: ton_client::Client<S>,
    count: usize,
    batch_per_tick: Option<usize>,
) -> anyhow::Result<Vec<u64>> {
    let mut times = Vec::with_capacity(count);
    let mut ticks = batch_per_tick.map(|_| tokio::time::interval(Duration::from_millis(5)));
    let batch = batch_per_tick.unwrap_or(count);
    while times.len() < count {
        if let Some(ticks) = &mut ticks {
            ticks.tick().await;
        }
        for _ in 0..batch.min(count - times.len()) {
            let before = Instant::now();
            black_box(client.sync().await?);
            times.push(before.elapsed().as_nanos() as u64);
        }
    }
    Ok(times)
}

pub struct Sample {
    wall: Instant,
    cpu: Duration,
}

impl Sample {
    pub fn start() -> Self {
        Self {
            wall: Instant::now(),
            cpu: cpu_time(),
        }
    }

    pub fn report(self, name: &str, mut times: Vec<u64>) -> f64 {
        let wall = self.wall.elapsed().as_secs_f64();
        let cpu = (cpu_time() - self.cpu).as_secs_f64();
        let n = times.len();
        let rps = n as f64 / wall;
        times.sort_unstable();
        let percentile = |p: usize| times[(n * p).div_ceil(100) - 1];
        println!(
            "{name},{n},{rps:.0},{:.1},{:.0},{},{}",
            cpu * 100.0 / wall,
            cpu * 1e9 / n as f64,
            percentile(95),
            percentile(99)
        );
        rps
    }
}

fn cpu_time() -> Duration {
    clock_gettime(ClockId::ProcessCPUTime).try_into().unwrap()
}
