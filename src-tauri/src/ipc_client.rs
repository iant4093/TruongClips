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
        fn GetCurrentProcess() -> *mut c_void;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn LocalFree(hmem: *mut c_void) -> *mut c_void;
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
        fn GetSecurityInfo(
            handle: *mut c_void,
            object_type: u32,
            security_info: u32,
            ppsid_owner: *mut *mut c_void,
            ppsid_group: *mut *mut c_void,
            ppdacl: *mut *mut c_void,
            ppsacl: *mut *mut c_void,
            ppsecurity_descriptor: *mut *mut c_void,
        ) -> u32;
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

    struct OwnedLocalMem(*mut c_void);
    impl Drop for OwnedLocalMem {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    LocalFree(self.0);
                }
            }
        }
    }

    fn current_user_sid_buf() -> Result<Vec<u64>, String> {
        const TOKEN_QUERY: u32 = 0x0008;
        const TOKEN_USER_CLASS: u32 = 1;
        let mut token: *mut c_void = std::ptr::null_mut();
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0
            || token.is_null()
        {
            return Err("Failed to query current process token for IPC verification".into());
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

    // Query the kernel object owner SID directly on the open pipe handle (eliminating PID-reuse
    // TOCTOU and succeeding even when daemon runs at High integrity and UI runs at Medium integrity).
    const SE_KERNEL_OBJECT: u32 = 6;
    const OWNER_SECURITY_INFORMATION: u32 = 0x0000_0001;
    const ERROR_SUCCESS: u32 = 0;

    let mut owner_sid: *mut c_void = std::ptr::null_mut();
    let mut sd: *mut c_void = std::ptr::null_mut();
    let status = unsafe {
        GetSecurityInfo(
            pipe.as_raw_handle(),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner_sid,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut sd,
        )
    };
    let _sd_guard = OwnedLocalMem(sd);
    if status != ERROR_SUCCESS || sd.is_null() || owner_sid.is_null() {
        return Err("Refusing IPC connection: could not verify Named Pipe owner SID".into());
    }

    let self_buf = current_user_sid_buf()?;
    let self_sid = unsafe { *(self_buf.as_ptr().cast::<*mut c_void>()) };
    if self_sid.is_null() || unsafe { EqualSid(self_sid, owner_sid) } == 0 {
        return Err(
            "Refusing IPC connection: Named Pipe owner SID does not match current user".into(),
        );
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn open_named_pipe_client(
    endpoint: &str,
) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    use std::ffi::c_void;
    use tokio::net::windows::named_pipe::NamedPipeClient;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *mut c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: *mut c_void,
        ) -> *mut c_void;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    // Request exact client read/write/attribute/owner-query rights without FILE_CREATE_PIPE_INSTANCE
    // (0x0004) so a Medium-IL UI cleanly connects to an elevated High-IL daemon whose DACL withholds
    // 0x0004 from the non-elevated user SID. Limit server impersonation to SECURITY_IDENTIFICATION.
    const PIPE_CLIENT_ACCESS: u32 = 0x0012_0183;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
    const SECURITY_SQOS_PRESENT: u32 = 0x0010_0000;
    const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;
    const INVALID_HANDLE_VALUE: *mut c_void = (-1isize) as *mut c_void;

    let wide: Vec<u16> = endpoint.encode_utf16().chain(std::iter::once(0)).collect();
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            PIPE_CLIENT_ACCESS,
            0,
            std::ptr::null_mut(),
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    match unsafe { NamedPipeClient::from_raw_handle(handle) } {
        Ok(client) => Ok(client),
        Err(err) => {
            unsafe {
                CloseHandle(handle);
            }
            Err(err)
        }
    }
}

async fn send_inner(endpoint: &str, request: &IpcRequest) -> Result<IpcResponse, String> {
    #[cfg(target_os = "windows")]
    {
        // Retry transiently when ERROR_PIPE_BUSY (231) occurs while the server recycles pipe instances.
        let mut client = loop {
            match open_named_pipe_client(endpoint) {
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
