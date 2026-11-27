use std::time::Duration;
use tokio::sync::watch;
use tracing::info;
use tracing_subscriber::EnvFilter;
use truongclips_core::default_ipc_endpoint;
use truongclips_daemon::ipc_server::run_ipc_server;

fn parse_delay_secs() -> u64 {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--delay-secs" {
            if let Some(val) = args.next() {
                if let Ok(secs) = val.parse::<u64>() {
                    return secs.min(120);
                }
            }
        }
    }
    0
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let delay_secs = parse_delay_secs();
    if delay_secs > 0 {
        info!(
            "Delayed silent startup active: waiting {delay_secs}s for USB/Bluetooth audio initialization"
        );
        tokio::time::sleep(Duration::from_secs(delay_secs)).await;
    }

    let endpoint = default_ipc_endpoint();
    let (shutdown_tx, _) = watch::channel(false);

    let ctrlc_tx = shutdown_tx.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            info!("received shutdown signal");
            let _ = ctrlc_tx.send(true);
        }
    });

    run_ipc_server(endpoint, None, shutdown_tx).await
}
