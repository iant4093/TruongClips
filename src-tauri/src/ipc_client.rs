use std::time::Duration;
use truongclips_core::{read_frame, write_frame, IpcRequest, IpcResponse};

const IPC_TIMEOUT: Duration = Duration::from_secs(2);

pub async fn send_request(endpoint: &str, request: &IpcRequest) -> Result<IpcResponse, String> {
    send_request_with_timeout(endpoint, request, IPC_TIMEOUT).await
}

pub async fn send_request_with_timeout(
    endpoint: &str,
    request: &IpcRequest,
    timeout: Duration,
) -> Result<IpcResponse, String> {
    tokio::time::timeout(timeout, send_inner(endpoint, request))
        .await
        .map_err(|_| "Timed out waiting for truongclips-daemon over IPC.".to_string())?
}

async fn send_inner(endpoint: &str, request: &IpcRequest) -> Result<IpcResponse, String> {
    #[cfg(target_os = "windows")]
    {
        use tokio::net::windows::named_pipe::ClientOptions;

        // Limit pipe server impersonation to SECURITY_IDENTIFICATION (never SECURITY_IMPERSONATION).
        const SECURITY_SQOS_PRESENT: u32 = 0x0010_0000;
        const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;

        // Retry transiently when ERROR_PIPE_BUSY (231) occurs while the server recycles pipe instances.
        let mut client = loop {
            match ClientOptions::new()
                .security_qos_flags(SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION)
                .open(endpoint)
            {
                Ok(c) => break c,
                Err(err) if err.raw_os_error() == Some(231) => {
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
                Err(err) => return Err(format!("Daemon offline ({endpoint}): {err}")),
            }
        };
        write_frame(&mut client, request)
            .await
            .map_err(|err| format!("IPC write failed: {err}"))?;
        read_frame(&mut client)
            .await
            .map_err(|err| format!("IPC read failed: {err}"))
    }

    #[cfg(not(target_os = "windows"))]
    {
        use tokio::net::UnixStream;

        let mut client = UnixStream::connect(endpoint)
            .await
            .map_err(|err| format!("Daemon offline ({endpoint}): {err}"))?;
        write_frame(&mut client, request)
            .await
            .map_err(|err| format!("IPC write failed: {err}"))?;
        read_frame(&mut client)
            .await
            .map_err(|err| format!("IPC read failed: {err}"))
    }
}
