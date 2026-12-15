mod transport;

use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use ton_client::{ConfigSource, TonClientBuilder};
use ton_client_load::{CLIENTS, CSV_HEADER, run_scenario};
use ton_config::{LiteServer, LiteServerId, TonConfig};
use tower::service_fn;

const NODES: usize = 8;

#[tokio::main(worker_threads = 4)]
async fn main() -> anyhow::Result<()> {
    if !std::env::args().any(|arg| arg == "--bench") {
        return Ok(());
    }

    println!("{CSV_HEADER}");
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
            .build()?;

    for (scenario, count, concurrency, delay_ms) in [
        ("cold", 1, CLIENTS, 0),
        ("warmup", 256, CLIENTS, 0),
        ("serial", 100_000, 1, 0),
        ("parallel", 8192, CLIENTS, 0),
        ("paced", 4096, CLIENTS, 0),
        ("healthy", 256, CLIENTS, 1),
        ("degraded", 256, CLIENTS, 10),
        ("recovered", 256, CLIENTS, 1),
    ] {
        latency.store(delay_ms, Ordering::Relaxed);
        let batch = (scenario == "paced").then_some(16);
        run_scenario(&client, scenario, count, concurrency, batch).await?;
    }
    Ok(())
}
