use tokio::sync::watch;
use tracing::info;
use tracing_subscriber::EnvFilter;
use truongclips_core::default_ipc_endpoint;
use truongclips_daemon::ipc_server::run_ipc_server;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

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
