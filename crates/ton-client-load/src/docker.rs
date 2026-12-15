use crate::{CLIENTS, CSV_HEADER, LOAD_DRIVER, run_scenario};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use testcontainers_ton::LocalLiteServer;
use ton_client::{ConfigSource, TonClientBuilder};
use ton_config::{LiteServer, LiteServerId, TonConfig};
#[cfg(not(feature = "tonlibjson"))]
use ton_liteserver_client::{LiteServerAdapter as Adapter, MakeLiteServerAdapter as MakeAdapter};
#[cfg(feature = "tonlibjson")]
use tonlibjson_client::{MakeTonlibjsonAdapter as MakeAdapter, TonlibjsonAdapter as Adapter};
use tower::{Service, ServiceExt, service_fn};

enum Workload {
    Standard,
    Asymmetric,
}

pub async fn asymmetric_liteservers() -> anyhow::Result<()> {
    let servers = LocalLiteServer::asymmetric_pair().await?;
    asymmetric_load(&servers, ["fast", "slow"]).await
}

pub async fn three_liteservers() -> anyhow::Result<()> {
    let servers = LocalLiteServer::asymmetric_trio().await?;
    asymmetric_load(&servers, ["fast_a", "fast_b", "slow"]).await
}

pub async fn two_liteservers() -> anyhow::Result<()> {
    let servers = LocalLiteServer::pair().await?;
    let mut totals = [0_u64; 2];

    // Alternate the order while both servers keep following the same chain.
    for nodes in [1, 2, 2, 1, 1, 2] {
        let counts: [_; 2] = std::array::from_fn(|_| Arc::default());
        let client = measured_client(&servers[..nodes], &counts)?;
        println!("LiteServers={nodes}");
        let calls = run_pool(client, &counts, Workload::Standard).await?;
        println!("parallel Sync attempts per LiteServer: {calls:?}");
        if nodes == 2 {
            totals[0] += calls[0];
            totals[1] += calls[1];
        } else {
            assert_eq!(calls[1], 0);
        }
    }

    assert_ne!(servers[0].addr(), servers[1].addr());
    assert!(totals.iter().all(|&n| n > 0));
    Ok(())
}

pub async fn liteserver_load() -> anyhow::Result<()> {
    let server = LocalLiteServer::shared_exclusive().await?;
    let client = TonClientBuilder::<MakeAdapter>::from_config(server.config()).build()?;

    run_pool(client, &[], Workload::Standard).await?;

    Ok(())
}

async fn asymmetric_load<const N: usize>(
    servers: &[LocalLiteServer; N],
    names: [&str; N],
) -> anyhow::Result<()> {
    println!("adapter: {}", std::any::type_name::<Adapter>());
    println!("{CSV_HEADER}");
    let mut rates = [0.0; N];
    for i in 0..N {
        rates[i] = standalone_rps(&servers[i], names[i]).await?;
    }
    let (slow, fast) = rates.split_last().unwrap();
    anyhow::ensure!(
        fast.iter().all(|rps| rps > slow),
        "unexpected RPS: {rates:?}"
    );

    let counts: [_; N] = std::array::from_fn(|_| Arc::default());
    let client = measured_client(servers, &counts)?;
    println!("attempt order: {}", names.join(", "));
    let totals = run_pool(client, &counts, Workload::Asymmetric).await?;

    let (slow, fast) = totals.split_last().unwrap();
    anyhow::ensure!(
        *slow > 0 && fast.iter().all(|calls| calls > slow),
        "unexpected parallel attempts for {names:?} (slow last): {totals:?}"
    );
    Ok(())
}

async fn standalone_rps(server: &LocalLiteServer, name: &str) -> anyhow::Result<f64> {
    let mut client = TonClientBuilder::<MakeAdapter>::from_config(server.config()).build()?;
    client.sync().await?;
    run_scenario(&client, "warmup", 64, CLIENTS, None).await?;
    run_scenario(&client, name, 512, CLIENTS, None).await
}

async fn run_pool<const N: usize>(
    mut client: ton_client::Client<impl ton_client::TonService>,
    counts: &[Arc<AtomicU64>; N],
    workload: Workload,
) -> anyhow::Result<[u64; N]> {
    let first = client.sync().await?;
    let (warmup, serial, rounds) = match workload {
        Workload::Standard => {
            println!("{CSV_HEADER}");
            (64, 8192, 1)
        }
        Workload::Asymmetric => (256, 4096, 3),
    };
    run_scenario(&client, "warmup", warmup, CLIENTS, None).await?;

    let measure = async |name: &str, count, concurrency, batch| -> anyhow::Result<[u64; N]> {
        for counter in counts {
            counter.store(0, Ordering::Relaxed);
        }
        run_scenario(&client, name, count, concurrency, batch).await?;
        let calls = counts.each_ref().map(|n| n.load(Ordering::Relaxed));
        if N > 0 {
            assert!(calls.iter().sum::<u64>() >= (count * concurrency) as u64);
        }
        if matches!(workload, Workload::Asymmetric) {
            println!("{name} attempts: {calls:?}");
        }
        Ok(calls)
    };

    let mut totals = [0; N];
    for _ in 0..rounds {
        measure("serial", serial, 1, None).await?;
        let calls = measure("parallel", 4096, CLIENTS, None).await?;
        measure("paced", 2048, CLIENTS, Some(4)).await?;
        for (total, calls) in totals.iter_mut().zip(calls) {
            *total += calls;
        }
    }

    let last = client.sync().await?;
    assert_eq!(last.workchain, -1);
    assert!(last.seqno >= first.seqno);
    Ok(totals)
}

fn measured_client(
    servers: &[LocalLiteServer],
    counts: &[Arc<AtomicU64>],
) -> anyhow::Result<ton_client::Client<impl ton_client::TonService>> {
    let mut config = servers[0].config().clone();
    let mut endpoints = std::collections::HashMap::new();
    // The image reuses one key. Discovery gets distinct local IDs, while
    // the adapter receives the original configuration for the ADNL handshake.
    config.liteservers.clear();
    for (server, count) in servers.iter().zip(counts) {
        let addr = server.addr();
        endpoints.insert(addr, (server.config().clone(), count.clone()));
        let id = LiteServerId {
            key: addr.to_string(),
        };
        config.liteservers.push(LiteServer::new(id, addr));
    }
    let factory = service_fn(move |node: TonConfig| {
        let (config, calls) = endpoints[&node.liteservers[0].addr].clone();
        Box::pin(async move {
            let inner = MakeAdapter.oneshot(config).await?;
            Ok::<_, anyhow::Error>(Counted { inner, calls })
        })
    });
    TonClientBuilder::with_factory_and_source(factory, ConfigSource::Config { config }).build()
}

#[derive(Clone)]
struct Counted {
    inner: Adapter,
    calls: Arc<AtomicU64>,
}

impl<R> Service<R> for Counted
where
    Adapter: Service<R>,
{
    type Response = <Adapter as Service<R>>::Response;
    type Error = <Adapter as Service<R>>::Error;
    type Future = <Adapter as Service<R>>::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Service::<R>::poll_ready(&mut self.inner, cx)
    }

    fn call(&mut self, request: R) -> Self::Future {
        if LOAD_DRIVER.try_with(|_| ()).is_ok() {
            self.calls.fetch_add(1, Ordering::Relaxed);
        }
        self.inner.call(request)
    }
}
