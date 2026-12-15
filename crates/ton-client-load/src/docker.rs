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

const PARALLEL_PER_CLIENT: usize = 4096;

pub async fn asymmetric_liteservers() -> anyhow::Result<()> {
    let servers = LocalLiteServer::asymmetric_pair().await?;

    let [fast, slow] = asymmetric_load(&servers, ["fast", "slow"]).await?;

    assert!(fast > slow && slow > 0, "fast={fast}, slow={slow}");
    Ok(())
}

pub async fn three_liteservers() -> anyhow::Result<()> {
    let servers = LocalLiteServer::asymmetric_trio().await?;

    let [a, b, slow] = asymmetric_load(&servers, ["fast_a", "fast_b", "slow"]).await?;

    assert!(a.min(b) > slow && slow > 0, "fast={a}, {b}, slow={slow}");
    Ok(())
}

pub async fn two_liteservers() -> anyhow::Result<()> {
    let servers = LocalLiteServer::pair().await?;
    let mut totals = [0_u64; 2];

    // Alternate the order while both servers keep following the same chain.
    for nodes in [1, 2, 2, 1, 1, 2] {
        let counts = [Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0))];
        let client = measured_client(&servers[..nodes], &counts)?;
        println!("LiteServers={nodes}");
        let calls = docker_scenarios(client, &counts).await?;
        println!("parallel Sync attempts per LiteServer: {calls:?}");
        assert!(calls.iter().sum::<u64>() >= (PARALLEL_PER_CLIENT * CLIENTS) as u64);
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

    docker_scenarios(client, &[]).await?;

    Ok(())
}

async fn asymmetric_load<const N: usize>(
    servers: &[LocalLiteServer; N],
    names: [&str; N],
) -> anyhow::Result<[u64; N]> {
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

    let counts: [_; N] = std::array::from_fn(|_| Arc::new(AtomicU64::new(0)));
    let mut client = measured_client(servers, &counts)?;
    let first = client.sync().await?;
    run_scenario(&client, "warmup", 256, CLIENTS, None).await?;
    let mut totals = [0; N];
    println!("attempt order: {}", names.join(", "));
    for _ in 0..3 {
        for (name, count, concurrency, batch) in [
            ("serial", 4096, 1, None),
            ("parallel", PARALLEL_PER_CLIENT, CLIENTS, None),
            ("paced", 2048, CLIENTS, Some(4)),
        ] {
            for counter in &counts {
                counter.store(0, Ordering::Relaxed);
            }
            run_scenario(&client, name, count, concurrency, batch).await?;
            let calls = counts.each_ref().map(|n| n.load(Ordering::Relaxed));
            println!("{name} attempts: {calls:?}");
            assert!(calls.iter().sum::<u64>() >= (count * concurrency) as u64);
            if name == "parallel" {
                for (total, calls) in totals.iter_mut().zip(calls) {
                    *total += calls;
                }
            }
        }
    }
    let last = client.sync().await?;
    assert_eq!(last.workchain, -1);
    assert!(last.seqno >= first.seqno);
    Ok(totals)
}

async fn standalone_rps(server: &LocalLiteServer, name: &str) -> anyhow::Result<f64> {
    let mut client = TonClientBuilder::<MakeAdapter>::from_config(server.config()).build()?;
    client.sync().await?;
    run_scenario(&client, "warmup", 64, CLIENTS, None).await?;
    run_scenario(&client, name, 512, CLIENTS, None).await
}

async fn docker_scenarios<const N: usize>(
    mut client: ton_client::Client<impl ton_client::TonService>,
    counts: &[Arc<AtomicU64>; N],
) -> anyhow::Result<[u64; N]> {
    let first = client.sync().await?;
    println!("{CSV_HEADER}");
    run_scenario(&client, "warmup", 64, CLIENTS, None).await?;
    run_scenario(&client, "serial", 8192, 1, None).await?;
    for count in counts {
        count.store(0, Ordering::Relaxed);
    }
    run_scenario(&client, "parallel", PARALLEL_PER_CLIENT, CLIENTS, None).await?;
    let calls = counts.each_ref().map(|n| n.load(Ordering::Relaxed));
    run_scenario(&client, "paced", 2048, CLIENTS, Some(4)).await?;
    let last = client.sync().await?;

    assert_eq!(last.workchain, -1);
    assert!(last.seqno >= first.seqno);
    Ok(calls)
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
