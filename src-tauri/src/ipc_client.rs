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
    send_if_running(endpoint, request, timeout)
        .await?
        .ok_or_else(|| "The recorder isn't running.".to_string())
}

/// A missing recorder is safe to skip during install. A running recorder
/// that did not answer is not safe to restart.
pub(crate) async fn send_if_running(
    endpoint: &str,
    request: &IpcRequest,
    timeout: Duration,
) -> Result<Option<IpcResponse>, String> {
    tokio::time::timeout(timeout, send_inner(endpoint, request))
        .await
        .map_err(|_| "The recorder didn't answer. Try again.".to_string())?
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
        fn GetAce(p_acl: *mut c_void, dw_ace_index: u32, p_ace: *mut *mut c_void) -> i32;
        fn IsValidSid(p_sid: *mut c_void) -> i32;
        fn GetSidIdentifierAuthority(p_sid: *mut c_void) -> *const [u8; 6];
        fn GetSidSubAuthorityCount(p_sid: *mut c_void) -> *const u8;
        fn GetSidSubAuthority(p_sid: *mut c_void, n_sub_authority: u32) -> *const u32;
    }

    #[repr(C)]
    struct WinAcl {
        acl_revision: u8,
        sbz1: u8,
        acl_size: u16,
        ace_count: u16,
        sbz2: u16,
    }

    #[repr(C)]
    struct WinAceHeader {
        ace_type: u8,
        ace_flags: u8,
        ace_size: u16,
    }

    #[repr(C)]
    struct WinMandatoryLabelAce {
        header: WinAceHeader,
        mask: u32,
        sid_start: u32,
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

    // Query both the kernel object owner SID and Mandatory Integrity Label directly on the open
    // pipe handle (eliminating PID-reuse TOCTOU, supporting High-IL daemon <-> Medium-IL UI, and
    // blocking Low-IL same-user sandboxed processes from pre-squatting/spoofing the pipe).
    const SE_KERNEL_OBJECT: u32 = 6;
    const OWNER_SECURITY_INFORMATION: u32 = 0x0000_0001;
    const LABEL_SECURITY_INFORMATION: u32 = 0x0000_0010;
    const ERROR_SUCCESS: u32 = 0;
    const SYSTEM_MANDATORY_LABEL_ACE_TYPE: u8 = 0x11;
    const SECURITY_MANDATORY_LABEL_AUTHORITY: [u8; 6] = [0, 0, 0, 0, 0, 16];
    const SECURITY_MANDATORY_MEDIUM_RID: u32 = 0x0000_2000;

    let mut owner_sid: *mut c_void = std::ptr::null_mut();
    let mut sacl: *mut c_void = std::ptr::null_mut();
    let mut sd: *mut c_void = std::ptr::null_mut();
    let status = unsafe {
        GetSecurityInfo(
            pipe.as_raw_handle(),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION | LABEL_SECURITY_INFORMATION,
            &mut owner_sid,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut sacl,
            &mut sd,
        )
    };
    let _sd_guard = OwnedLocalMem(sd);
    if status != ERROR_SUCCESS || sd.is_null() || owner_sid.is_null() {
        return Err("Refusing IPC connection: could not verify Named Pipe owner SID".into());
    }

    static CACHED_SELF_SID: std::sync::OnceLock<Result<Vec<u64>, String>> =
        std::sync::OnceLock::new();
    let self_buf = CACHED_SELF_SID
        .get_or_init(current_user_sid_buf)
        .as_ref()
        .map_err(Clone::clone)?;
    let self_sid = unsafe { *(self_buf.as_ptr().cast::<*mut c_void>()) };
    if self_sid.is_null() || unsafe { EqualSid(self_sid, owner_sid) } == 0 {
        return Err(
            "Refusing IPC connection: Named Pipe owner SID does not match current user".into(),
        );
    }

    if sacl.is_null() {
        return Err(
            "Refusing IPC connection: Named Pipe is missing an explicit Mandatory Integrity Label"
                .into(),
        );
    }
    let ace_count = unsafe { (*(sacl.cast::<WinAcl>())).ace_count };
    let mut verified_medium_or_higher = false;
    for idx in 0..u32::from(ace_count) {
        let mut ace_ptr: *mut c_void = std::ptr::null_mut();
        if unsafe { GetAce(sacl, idx, &mut ace_ptr) } == 0 || ace_ptr.is_null() {
            continue;
        }
        let header = unsafe { &*(ace_ptr.cast::<WinAceHeader>()) };
        if header.ace_type != SYSTEM_MANDATORY_LABEL_ACE_TYPE
            || usize::from(header.ace_size) < std::mem::size_of::<WinMandatoryLabelAce>()
        {
            continue;
        }
        let label_sid = unsafe { (ace_ptr.cast::<u8>().add(8)).cast::<c_void>() };
        if unsafe { IsValidSid(label_sid) } == 0 {
            continue;
        }
        let auth_ptr = unsafe { GetSidIdentifierAuthority(label_sid) };
        let count_ptr = unsafe { GetSidSubAuthorityCount(label_sid) };
        if auth_ptr.is_null() || count_ptr.is_null() {
            continue;
        }
        let sub_count = unsafe { *count_ptr };
        if sub_count == 0 || unsafe { *auth_ptr } != SECURITY_MANDATORY_LABEL_AUTHORITY {
            continue;
        }
        let rid_ptr = unsafe { GetSidSubAuthority(label_sid, u32::from(sub_count - 1)) };
        if !rid_ptr.is_null() && unsafe { *rid_ptr } >= SECURITY_MANDATORY_MEDIUM_RID {
            verified_medium_or_higher = true;
            break;
        }
    }
    if !verified_medium_or_higher {
        return Err(
            "Refusing IPC connection: Named Pipe Mandatory Integrity Level is below Medium".into(),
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
    // `NamedPipeClient::from_raw_handle` transfers handle ownership to `mio::sys::windows::Handle`
    // unconditionally before `PollEvented::new`, so Tokio/Mio closes `handle` even on `Err`.
    unsafe { NamedPipeClient::from_raw_handle(handle) }
}

async fn send_inner(endpoint: &str, request: &IpcRequest) -> Result<Option<IpcResponse>, String> {
    #[cfg(target_os = "windows")]
    {
        // Retry transiently when ERROR_PIPE_BUSY (231) occurs while the server recycles pipe instances.
        let mut client = loop {
            match open_named_pipe_client(endpoint) {
                Ok(c) => break c,
                Err(err) if err.raw_os_error() == Some(231) => {
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(err) => return Err(format!("Couldn't reach the recorder ({err}).")),
            }
        };
        verify_pipe_server_same_user(&client)?;
        write_frame(&mut client, request)
            .await
            .map_err(|err| format!("IPC write failed: {err}"))?;
        read_frame(&mut client)
            .await
            .map(Some)
            .map_err(|err| format!("IPC read failed: {err}"))
    }

    #[cfg(not(target_os = "windows"))]
    {
        use tokio::net::UnixStream;

        extern "C" {
            fn geteuid() -> u32;
        }

        let mut client = match UnixStream::connect(endpoint).await {
            Ok(c) => c,
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                return Ok(None)
            }
            Err(err) => return Err(format!("Couldn't reach the recorder ({err}).")),
        };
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
            .map(Some)
            .map_err(|err| format!("IPC read failed: {err}"))
    }
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;
    use std::ffi::c_void;
    use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};

    #[repr(C)]
    struct TestSecAttr {
        n_length: u32,
        lp_security_descriptor: *mut c_void,
        b_inherit_handle: i32,
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            string_sd: *const u16,
            string_sd_revision: u32,
            security_descriptor: *mut *mut c_void,
            security_descriptor_size: *mut u32,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn LocalFree(hmem: *mut c_void) -> *mut c_void;
    }

    fn create_test_pipe_with_sddl(endpoint: &str, sddl: &str) -> NamedPipeServer {
        let wide: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
        let mut sd_ptr: *mut c_void = std::ptr::null_mut();
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide.as_ptr(),
                1,
                &mut sd_ptr,
                std::ptr::null_mut(),
            )
        };
        assert!(ok != 0 && !sd_ptr.is_null(), "valid test SDDL");
        let mut sa = TestSecAttr {
            n_length: std::mem::size_of::<TestSecAttr>() as u32,
            lp_security_descriptor: sd_ptr,
            b_inherit_handle: 0,
        };
        let mut opts = ServerOptions::new();
        opts.first_pipe_instance(true).reject_remote_clients(true);
        let server = unsafe {
            opts.create_with_security_attributes_raw(
                endpoint,
                (&mut sa as *mut TestSecAttr).cast::<c_void>(),
            )
        }
        .expect("create test pipe");
        unsafe {
            LocalFree(sd_ptr);
        }
        server
    }

    #[tokio::test]
    async fn verifies_explicit_medium_il_sacl_and_rejects_low_il_or_missing_sacl() {
        let pid = std::process::id();

        // 1. Hardened Medium-IL SDDL with OWNER_RIGHTS (matches daemon) must pass
        let ep_med = format!(r"\\.\pipe\truongclips-test-med-{pid}");
        let _srv_med = create_test_pipe_with_sddl(
            &ep_med,
            "D:P(A;;RC;;;OW)(A;;0x0012019f;;;AU)(A;;GA;;;SY)S:(ML;;NRNW;;;ME)",
        );
        let client_med = open_named_pipe_client(&ep_med).expect("open medium pipe");
        verify_pipe_server_same_user(&client_med).expect("Medium-IL pipe must pass verification");

        // 2. Low-IL SDDL pipe (sandbox squatter) must be rejected
        let ep_low = format!(r"\\.\pipe\truongclips-test-low-{pid}");
        let _srv_low = create_test_pipe_with_sddl(&ep_low, "S:(ML;;NW;;;LW)");
        let client_low = open_named_pipe_client(&ep_low).expect("open low pipe");
        assert!(
            verify_pipe_server_same_user(&client_low).is_err(),
            "Low-IL pipe must be rejected"
        );

        // 3. Pipe with no explicit SACL must be rejected
        let ep_none = format!(r"\\.\pipe\truongclips-test-nosacl-{pid}");
        let _srv_none = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&ep_none)
            .expect("create default pipe");
        let client_none = open_named_pipe_client(&ep_none).expect("open default pipe");
        assert!(
            verify_pipe_server_same_user(&client_none).is_err(),
            "Pipe without explicit Mandatory Integrity Label must be rejected"
        );
    }
}
