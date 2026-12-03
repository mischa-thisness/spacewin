//! Who is on the other end: user SID and session of tokens, processes and kernel objects.
//!
//! Local IPC peers (Named Pipe clients and servers) are authenticated by Windows identity
//! instead of by a shared secret. SIDs are compared in their string form (`S-1-5-21-...`).
//! [`listener_owner`] answers the same question for a loopback TCP port before a Bearer token
//! is sent to it.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_INSUFFICIENT_BUFFER, HANDLE, LocalFree,
};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, TCP_TABLE_CLASS, TCP_TABLE_OWNER_PID_CONNECTIONS,
    TCP_TABLE_OWNER_PID_LISTENER,
};
use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, GetSecurityInfo, SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, TOKEN_ELEVATION,
    TOKEN_QUERY, TOKEN_USER, TokenElevation, TokenSessionId, TokenUser,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::Shell::GetUserProfileDirectoryW;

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

/// Whether this process runs with an elevated (full administrator) token.
#[must_use]
pub fn current_process_is_elevated() -> bool {
    static ELEVATED: OnceLock<bool> = OnceLock::new();
    *ELEVATED.get_or_init(|| {
        with_process_token(unsafe { GetCurrentProcess() }, |token| {
            let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
            let mut needed = 0u32;
            let ok = unsafe {
                GetTokenInformation(
                    token,
                    TokenElevation,
                    (&raw mut elevation).cast(),
                    size_of::<TOKEN_ELEVATION>() as u32,
                    &mut needed,
                ) != 0
            };
            ok.then_some(elevation.TokenIsElevated != 0)
        })
        // If the token cannot be queried, assume elevated: the guarded paths stay correct.
        .unwrap_or(true)
    })
}

/// Profile folder of the user this process runs as, from the process token rather than the
/// `USERPROFILE` environment variable (which the user can override).
#[must_use]
pub fn current_profile_dir() -> Option<std::path::PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    with_process_token(unsafe { GetCurrentProcess() }, |token| {
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        if unsafe { GetUserProfileDirectoryW(token, buf.as_mut_ptr(), &mut len) } == 0 {
            return None;
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        (end > 0).then(|| std::ffi::OsString::from_wide(&buf[..end]).into())
    })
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

/// Who owns the TCP listener that a local connection to an address would reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListenerOwner {
    /// Nothing is listening there.
    NotListening,
    /// Every listener that could take the connection runs as the current user.
    CurrentUser,
    /// A listener runs as another account, or its owner cannot be determined. The PID is 0
    /// when the listener table itself could not be read.
    Other(u32),
}

struct ListenerRow {
    ip: IpAddr,
    port: u16,
    pid: u32,
}

/// Raw `MIB_TCPTABLE_OWNER_PID` / `MIB_TCP6TABLE_OWNER_PID` table of `class` as `u32` words
/// (both layouts consist of 4-byte fields only).
fn tcp_owner_table(family: u16, class: TCP_TABLE_CLASS) -> Option<Vec<u32>> {
    let mut bytes = 0u32;
    for _ in 0..4 {
        let mut buf = vec![0u32; (bytes as usize).div_ceil(4).max(1)];
        let mut size = (buf.len() * 4) as u32;
        let status = unsafe {
            GetExtendedTcpTable(
                buf.as_mut_ptr().cast(),
                &mut size,
                0,
                u32::from(family),
                class,
                0,
            )
        };
        match status {
            0 => return Some(buf),
            // The table can grow between the sizing call and the real one: leave headroom.
            ERROR_INSUFFICIENT_BUFFER => bytes = size + 256,
            _ => return None,
        }
    }
    None
}

fn tcp_listeners() -> Option<Vec<ListenerRow>> {
    let mut rows = Vec::new();

    // MIB_TCPROW_OWNER_PID: state, local addr, local port, remote addr, remote port, pid.
    let v4 = tcp_owner_table(AF_INET, TCP_TABLE_OWNER_PID_LISTENER)?;
    let count = *v4.first()? as usize;
    for row in v4[1..].as_chunks::<6>().0.iter().take(count) {
        rows.push(ListenerRow {
            ip: IpAddr::V4(Ipv4Addr::from(row[1].to_ne_bytes())),
            port: u16::from_be(row[2] as u16),
            pid: row[5],
        });
    }

    // MIB_TCP6ROW_OWNER_PID: local addr[16], scope, local port, remote addr[16], scope,
    // remote port, state, pid. IPv6 may be disabled, in which case there is nothing to add.
    if let Some(v6) = tcp_owner_table(AF_INET6, TCP_TABLE_OWNER_PID_LISTENER) {
        let count = v6.first().copied().unwrap_or(0) as usize;
        for row in v6[1..].as_chunks::<14>().0.iter().take(count) {
            let mut addr = [0u8; 16];
            for (chunk, word) in addr.as_chunks_mut::<4>().0.iter_mut().zip(&row[0..4]) {
                chunk.copy_from_slice(&word.to_ne_bytes());
            }
            rows.push(ListenerRow {
                ip: IpAddr::V6(Ipv6Addr::from(addr)),
                port: u16::from_be(row[5] as u16),
                pid: row[13],
            });
        }
    }
    Some(rows)
}

/// Find out who would answer a local TCP connection to `addr`, without connecting.
///
/// A listener bound to exactly `addr` takes precedence over wildcard listeners
/// (`0.0.0.0`, and the dual-stack `::` for IPv4 targets). Used before a credential is sent to
/// a loopback port, which any account on the machine may have bound first.
#[must_use]
pub fn listener_owner(addr: SocketAddr) -> ListenerOwner {
    let (Some(me), Some(rows)) = (current_user_sid(), tcp_listeners()) else {
        return ListenerOwner::Other(0);
    };
    let on_port = || rows.iter().filter(|r| r.port == addr.port());
    let mut pids: Vec<u32> = on_port().filter(|r| r.ip == addr.ip()).map(|r| r.pid).collect();
    if pids.is_empty() {
        pids = on_port()
            .filter(|r| r.ip.is_unspecified() && (r.ip.is_ipv6() || addr.is_ipv4()))
            .map(|r| r.pid)
            .collect();
    }
    if pids.is_empty() {
        return ListenerOwner::NotListening;
    }
    for pid in pids {
        if !process_user_sid(pid).is_some_and(|sid| same_sid(&sid, &me)) {
            return ListenerOwner::Other(pid);
        }
    }
    ListenerOwner::CurrentUser
}

/// PID of the local process whose TCP connection has local endpoint `client` and remote
/// endpoint `server`, i.e. the client of a connection this process accepted on `server`.
/// `None` when the connection is not local or is gone. Used for audit log lines only.
#[must_use]
pub fn tcp_client_pid(client: SocketAddr, server: SocketAddr) -> Option<u32> {
    match (client, server) {
        (SocketAddr::V4(c), SocketAddr::V4(s)) => {
            // MIB_TCPROW_OWNER_PID: state, local addr, local port, remote addr, remote port, pid.
            let table = tcp_owner_table(AF_INET, TCP_TABLE_OWNER_PID_CONNECTIONS)?;
            let count = *table.first()? as usize;
            let (rows, _) = table[1..].as_chunks::<6>();
            rows.iter().take(count).find_map(|row| {
                let matches = Ipv4Addr::from(row[1].to_ne_bytes()) == *c.ip()
                    && u16::from_be(row[2] as u16) == c.port()
                    && Ipv4Addr::from(row[3].to_ne_bytes()) == *s.ip()
                    && u16::from_be(row[4] as u16) == s.port();
                matches.then_some(row[5])
            })
        }
        (SocketAddr::V6(c), SocketAddr::V6(s)) => {
            // MIB_TCP6ROW_OWNER_PID: local addr[16], scope, local port, remote addr[16], scope,
            // remote port, state, pid.
            let table = tcp_owner_table(AF_INET6, TCP_TABLE_OWNER_PID_CONNECTIONS)?;
            let count = table.first().copied().unwrap_or(0) as usize;
            let addr = |words: &[u32]| {
                let mut bytes = [0u8; 16];
                for (chunk, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(words) {
                    chunk.copy_from_slice(&word.to_ne_bytes());
                }
                Ipv6Addr::from(bytes)
            };
            let (rows, _) = table[1..].as_chunks::<14>();
            rows.iter().take(count).find_map(|row| {
                let matches = addr(&row[0..4]) == *c.ip()
                    && u16::from_be(row[5] as u16) == c.port()
                    && addr(&row[6..10]) == *s.ip()
                    && u16::from_be(row[11] as u16) == s.port();
                matches.then_some(row[13])
            })
        }
        _ => None,
    }
}

/// `pid=<n> user=<self|other|unknown>` for audit log lines: whether `pid` runs as the same
/// account as this process. Never includes the SID or account name.
#[must_use]
pub fn describe_peer_process(pid: Option<u32>) -> String {
    let Some(pid) = pid else {
        return "pid=unknown user=unknown".to_owned();
    };
    let user = match (current_user_sid(), process_user_sid(pid)) {
        (Some(me), Some(them)) if same_sid(&me, &them) => "self",
        (Some(_), Some(_)) => "other",
        _ => "unknown",
    };
    format!("pid={pid} user={user}")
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
    fn own_listeners_are_recognised_and_closed_ports_are_not_listening() {
        use std::net::TcpListener;

        let exact = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = exact.local_addr().unwrap();
        assert_eq!(listener_owner(addr), ListenerOwner::CurrentUser);
        drop(exact);
        assert_eq!(listener_owner(addr), ListenerOwner::NotListening);

        // A wildcard listener of ours also answers loopback connections.
        let wild = TcpListener::bind("0.0.0.0:0").expect("bind wildcard");
        let port = wild.local_addr().unwrap().port();
        let via_loopback = SocketAddr::from(([127, 0, 0, 1], port));
        assert_eq!(listener_owner(via_loopback), ListenerOwner::CurrentUser);
        drop(wild);

        // IPv6 loopback, where the stack has it.
        if let Ok(v6) = TcpListener::bind("[::1]:0") {
            let addr6 = v6.local_addr().unwrap();
            assert_eq!(listener_owner(addr6), ListenerOwner::CurrentUser);
            // An IPv6-only loopback listener does not answer the IPv4 loopback address.
            let v4_same_port = SocketAddr::from(([127, 0, 0, 1], addr6.port()));
            assert_ne!(listener_owner(v4_same_port), ListenerOwner::CurrentUser);
        }
    }

    #[test]
    fn unknown_process_has_no_identity() {
        // PID 0 (System Idle Process) can never be opened.
        assert!(process_user_sid(0).is_none());
        assert_eq!(describe_peer_process(None), "pid=unknown user=unknown");
        assert_eq!(describe_peer_process(Some(0)), "pid=0 user=unknown");
    }

    #[test]
    fn loopback_tcp_clients_resolve_to_their_process() {
        use std::net::{TcpListener, TcpStream};

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let server = listener.local_addr().unwrap();
        let client = TcpStream::connect(server).expect("connect");
        let (_accepted, peer) = listener.accept().expect("accept");
        assert_eq!(peer, client.local_addr().unwrap());
        assert_eq!(tcp_client_pid(peer, server), Some(std::process::id()));
        let own = format!("pid={} user=self", std::process::id());
        assert_eq!(describe_peer_process(tcp_client_pid(peer, server)), own);
        // Swapped endpoints or a different port match nothing.
        let elsewhere = SocketAddr::from(([127, 0, 0, 1], 1));
        assert_eq!(tcp_client_pid(peer, elsewhere), None);
    }
}
