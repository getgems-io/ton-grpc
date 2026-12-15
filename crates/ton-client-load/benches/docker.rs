#[cfg(any(feature = "adnl", feature = "tonlibjson"))]
use ton_client_load::docker;

#[cfg(not(any(feature = "adnl", feature = "tonlibjson")))]
fn main() {
    eprintln!("Select the adnl or tonlibjson feature to run a Docker benchmark.");
}

#[cfg(any(feature = "adnl", feature = "tonlibjson"))]
#[tokio::main(worker_threads = 4)]
async fn main() -> anyhow::Result<()> {
    // Require an explicit scenario, even when running all benchmarks with all features.
    if !std::env::args().any(|arg| arg == "--bench") {
        return Ok(());
    }
    let mut args = std::env::args().skip(1).filter(|arg| arg != "--bench");
    match (args.next().as_deref(), args.next()) {
        (None, None) => Ok(()),
        (Some("single"), None) => docker::liteserver_load().await,
        (Some("pair"), None) => docker::two_liteservers().await,
        (Some("asymmetric"), None) => docker::asymmetric_liteservers().await,
        (Some("trio"), None) => docker::three_liteservers().await,
        _ => anyhow::bail!("expected a single Docker scenario (single, pair, asymmetric, trio)"),
    }
}
