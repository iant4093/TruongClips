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

#[cfg(target_os = "windows")]
fn verify_pipe_server_same_user(
    pipe: &tokio::net::windows::named_pipe::NamedPipeClient,
) -> Result<(), String> {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetNamedPipeServerProcessId(pipe: *mut c_void, server_pid: *mut u32) -> i32;
        fn GetCurrentProcess() -> *mut c_void;
        fn OpenProcess(desired_access: u32, inherit: i32, process_id: u32) -> *mut c_void;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }
    #[link(name = "advapi32")]
    extern "system" {
        fn OpenProcessToken(
            process_handle: *mut c_void,
            desired_access: u32,
            token_handle: *mut *mut c_void,
        ) -> i32;
        fn GetTokenInformation(
            token_handle: *mut c_void,
            token_information_class: u32,
            token_information: *mut c_void,
            token_information_length: u32,
            return_length: *mut u32,
        ) -> i32;
        fn EqualSid(sid1: *mut c_void, sid2: *mut c_void) -> i32;
    }

    struct OwnedHandle(*mut c_void);
    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    fn process_user_sid_buf(proc_handle: *mut c_void) -> Result<Vec<u64>, String> {
        const TOKEN_QUERY: u32 = 0x0008;
        const TOKEN_USER_CLASS: u32 = 1;
        let mut token: *mut c_void = std::ptr::null_mut();
        if unsafe { OpenProcessToken(proc_handle, TOKEN_QUERY, &mut token) } == 0 || token.is_null()
        {
            return Err("Failed to query process token for IPC verification".into());
        }
        let _tok = OwnedHandle(token);
        let mut needed: u32 = 0;
        unsafe {
            GetTokenInformation(
                token,
                TOKEN_USER_CLASS,
                std::ptr::null_mut(),
                0,
                &mut needed,
            );
        }
        if needed < std::mem::size_of::<*mut c_void>() as u32 {
            return Err("Invalid TokenUser length during IPC verification".into());
        }
        let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
        if unsafe {
            GetTokenInformation(
                token,
                TOKEN_USER_CLASS,
                buf.as_mut_ptr().cast::<c_void>(),
                (buf.len() * 8) as u32,
                &mut needed,
            )
        } == 0
        {
            return Err("GetTokenInformation failed during IPC verification".into());
        }
        Ok(buf)
    }

    let mut server_pid: u32 = 0;
    if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut server_pid) } == 0
        || server_pid == 0
    {
        return Err("Could not verify Named Pipe server PID".into());
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    let server_proc = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, server_pid) };
    if server_proc.is_null() {
        return Err("Refusing to talk to IPC Named Pipe owned by another user/context".into());
    }
    let _proc_guard = OwnedHandle(server_proc);

    let self_buf = process_user_sid_buf(unsafe { GetCurrentProcess() })?;
    let server_buf = process_user_sid_buf(server_proc)?;
    let self_sid = unsafe { *(self_buf.as_ptr().cast::<*mut c_void>()) };
    let server_sid = unsafe { *(server_buf.as_ptr().cast::<*mut c_void>()) };
    if self_sid.is_null() || server_sid.is_null() || unsafe { EqualSid(self_sid, server_sid) } == 0
    {
        return Err(
            "Refusing IPC connection: Named Pipe server user SID does not match current user"
                .into(),
        );
    }
    Ok(())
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
        verify_pipe_server_same_user(&client)?;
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

        extern "C" {
            fn geteuid() -> u32;
        }

        let mut client = UnixStream::connect(endpoint)
            .await
            .map_err(|err| format!("Daemon offline ({endpoint}): {err}"))?;
        let expected_uid = unsafe { geteuid() };
        let peer_ok = client
            .peer_cred()
            .map(|cred| cred.uid() == expected_uid)
            .unwrap_or(false);
        if !peer_ok {
            return Err("Refusing IPC connection: daemon socket peer UID mismatch.".into());
        }
        write_frame(&mut client, request)
            .await
            .map_err(|err| format!("IPC write failed: {err}"))?;
        read_frame(&mut client)
            .await
            .map_err(|err| format!("IPC read failed: {err}"))
    }
}
