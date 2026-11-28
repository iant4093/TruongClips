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

        let mut client = ClientOptions::new()
            .open(endpoint)
            .map_err(|err| format!("Daemon offline ({endpoint}): {err}"))?;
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
