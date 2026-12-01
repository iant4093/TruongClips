#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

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

#[cfg(target_os = "windows")]
fn enable_per_monitor_dpi_awareness() {
    // DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2 == -4isize
    #[link(name = "user32")]
    extern "system" {
        fn SetProcessDpiAwarenessContext(value: isize) -> i32;
    }
    unsafe {
        let _ = SetProcessDpiAwarenessContext(-4);
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "windows")]
    enable_per_monitor_dpi_awareness();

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
            info!("received ctrl-c shutdown signal");
            let _ = ctrlc_tx.send(true);
        }
    });

    #[cfg(unix)]
    {
        let term_tx = shutdown_tx.clone();
        tokio::spawn(async move {
            if let Ok(mut sig) =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            {
                sig.recv().await;
                info!("received Unix SIGTERM shutdown signal");
                let _ = term_tx.send(true);
            }
        });
    }

    #[cfg(target_os = "windows")]
    {
        let logoff_tx = shutdown_tx.clone();
        tokio::spawn(async move {
            if let Ok(mut sig) = tokio::signal::windows::ctrl_logoff() {
                sig.recv().await;
                info!("received Windows logoff signal");
                let _ = logoff_tx.send(true);
            }
        });
        let shutdown_sig_tx = shutdown_tx.clone();
        tokio::spawn(async move {
            if let Ok(mut sig) = tokio::signal::windows::ctrl_shutdown() {
                sig.recv().await;
                info!("received Windows shutdown signal");
                let _ = shutdown_sig_tx.send(true);
            }
        });
        let close_tx = shutdown_tx.clone();
        tokio::spawn(async move {
            if let Ok(mut sig) = tokio::signal::windows::ctrl_close() {
                sig.recv().await;
                info!("received Windows close signal");
                let _ = close_tx.send(true);
            }
        });
    }

    run_ipc_server(endpoint, None, shutdown_tx).await
}
