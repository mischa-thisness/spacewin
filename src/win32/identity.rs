//! Who is on the other end: user SID and session of tokens, processes and kernel objects.
//!
//! Local IPC peers (Named Pipe clients and servers) are authenticated by Windows identity
//! instead of by a shared secret. SIDs are compared in their string form (`S-1-5-21-...`).

use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, GetSecurityInfo, SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, TOKEN_QUERY,
    TOKEN_USER, TokenSessionId, TokenUser,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};

/// String form of a SID, or `None` when it cannot be converted.
///
/// # Safety
/// `sid` must point to a valid SID for the duration of the call.
unsafe fn sid_to_string(sid: PSID) -> Option<String> {
    unsafe {
        if sid.is_null() {
            return None;
        }
        let mut sid_w: *mut u16 = std::ptr::null_mut();
        if ConvertSidToStringSidW(sid, &mut sid_w) == 0 || sid_w.is_null() {
            return None;
        }
        let mut len = 0usize;
        while *sid_w.add(len) != 0 {
            len += 1;
        }
        let out = String::from_utf16_lossy(std::slice::from_raw_parts(sid_w, len));
        LocalFree(sid_w.cast());
        Some(out)
    }
}

/// User SID of an access token opened with `TOKEN_QUERY`.
#[must_use]
pub(crate) fn token_user_sid(token: HANDLE) -> Option<String> {
    unsafe {
        // TOKEN_USER followed by the SID body; u64 storage keeps the buffer pointer-aligned.
        let mut buf = [0u64; 32];
        let mut needed = 0u32;
        if GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr().cast(),
            size_of_val(&buf) as u32,
            &mut needed,
        ) == 0
        {
            return None;
        }
        let user = &*buf.as_ptr().cast::<TOKEN_USER>();
        sid_to_string(user.User.Sid)
    }
}

/// Terminal Services session an access token belongs to.
#[must_use]
pub(crate) fn token_session_id(token: HANDLE) -> Option<u32> {
    let mut session = 0u32;
    let mut needed = 0u32;
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenSessionId,
            (&raw mut session).cast(),
            size_of::<u32>() as u32,
            &mut needed,
        ) != 0
    };
    ok.then_some(session)
}

fn with_process_token<T>(process: HANDLE, read: impl FnOnce(HANDLE) -> Option<T>) -> Option<T> {
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 {
            return None;
        }
        let out = read(token);
        CloseHandle(token);
        out
    }
}

/// String SID of the user this process runs as (e.g. `S-1-5-21-...`).
#[must_use]
pub fn current_user_sid() -> Option<String> {
    static SID: OnceLock<Option<String>> = OnceLock::new();
    SID.get_or_init(|| with_process_token(unsafe { GetCurrentProcess() }, token_user_sid))
        .clone()
}

/// Session this process runs in.
#[must_use]
pub fn current_session_id() -> Option<u32> {
    static SESSION: OnceLock<Option<u32>> = OnceLock::new();
    *SESSION.get_or_init(|| with_process_token(unsafe { GetCurrentProcess() }, token_session_id))
}

/// User SID a process runs as, or `None` when the process or its token cannot be opened
/// (it exited, or it belongs to another account or to the system).
#[must_use]
pub fn process_user_sid(pid: u32) -> Option<String> {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let sid = with_process_token(process, token_user_sid);
        CloseHandle(process);
        sid
    }
}

/// Owner SID of a kernel object (for example either end of a Named Pipe). The handle needs
/// `READ_CONTROL`. Without `SeRestorePrivilege` a process can only create objects owned by
/// its own user (or a group it holds as owner), so the owner tells who created the object.
#[must_use]
pub(crate) fn handle_owner_sid(handle: HANDLE) -> Option<String> {
    unsafe {
        let mut owner: PSID = std::ptr::null_mut();
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        let status = GetSecurityInfo(
            handle,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut sd,
        );
        if status != 0 {
            return None;
        }
        let out = sid_to_string(owner);
        if !sd.is_null() {
            LocalFree(sd);
        }
        out
    }
}

/// Case-insensitive SID string comparison.
#[must_use]
pub fn same_sid(a: &str, b: &str) -> bool {
    !a.is_empty() && a.eq_ignore_ascii_case(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_identity_is_available_and_consistent() {
        let sid = current_user_sid().expect("current user SID");
        assert!(sid.starts_with("S-1-"), "{sid}");
        assert!(current_session_id().is_some());
        // Our own process resolves to the same user.
        let own = process_user_sid(std::process::id()).expect("own process SID");
        assert!(same_sid(&own, &sid));
        assert!(!same_sid("", ""));
        assert!(!same_sid(&sid, "S-1-5-18"));
    }

    #[test]
    fn unknown_process_has_no_identity() {
        // PID 0 (System Idle Process) can never be opened.
        assert!(process_user_sid(0).is_none());
    }
}
