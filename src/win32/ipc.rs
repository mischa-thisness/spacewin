//! Single-instance mutex and local Named Pipe IPC.
//!
//! The pipe is scoped to one user in one session: `\\.\pipe\SpaceWin_v1-<user SID>-<session id>`
//! (see [`pipe_name`]). Access control is by Windows identity, not by a shared secret:
//!
//! - The pipe's DACL is protected and grants only the daemon's own user
//!   `FILE_GENERIC_READ | FILE_WRITE_DATA`. That is enough to connect, read and write, and it
//!   deliberately leaves out `FILE_CREATE_PIPE_INSTANCE` (part of `GENERIC_WRITE`), so no
//!   client can register a competing server instance. Clients must therefore open the pipe
//!   with [`PIPE_CLIENT_ACCESS`] rather than `GENERIC_READ | GENERIC_WRITE`.
//! - The server keeps a single instance (`FILE_FLAG_FIRST_PIPE_INSTANCE`, one instance at
//!   most) for its whole lifetime and reuses it for every client, so the name is never free
//!   while the daemon runs and creation fails closed if somebody else already holds the name.
//! - Before running a command the server checks that the connected client is the same user
//!   in the same session.
//! - Clients connect at `SECURITY_IDENTIFICATION` (the server cannot act as them) and check
//!   that the pipe is owned by their own user before sending anything.
//!
//! Because there is one instance, clients take turns: while it serves somebody else a client
//! gets `ERROR_PIPE_BUSY` and waits for it with `WaitNamedPipeW` (up to [`CLIENT_BUSY_WAIT`])
//! instead of reporting the daemon as not running. The server uses overlapped I/O with
//! deadlines, so a client that connects and stays silent, or never reads its reply, holds the
//! instance for at most [`SERVER_READ_TIMEOUT`] or [`SERVER_REPLY_TIMEOUT`].

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::mem::size_of;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    BOOL, CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_IO_PENDING,
    ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, FALSE, GetLastError, HANDLE, HWND, INVALID_HANDLE_VALUE,
    LocalFree, TRUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    PSECURITY_DESCRIPTOR, RevertToSelf, SECURITY_ATTRIBUTES, TOKEN_QUERY,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ, FILE_WRITE_DATA,
    PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_IDENTIFICATION, WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
    ImpersonateNamedPipeClient, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
    PIPE_WAIT, WaitNamedPipeW,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateMutexW, GetCurrentThread, INFINITE, OpenMutexW, OpenThreadToken,
    SYNCHRONIZATION_SYNCHRONIZE, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

use crate::sw_log;
use crate::win32::identity;

/// Common prefix of every SpaceWin pipe name; the user SID and session id follow.
pub const PIPE_NAME_PREFIX: &str = r"\\.\pipe\SpaceWin_v1";
/// Per-session, like the pipe: one daemon per interactive session.
pub const MUTEX_NAME: &str = r"Local\SpaceWinDaemonMutex_v1";
pub const WM_IPC_WAKE: u32 = WM_APP + 11;

/// Access mask a client must request when opening the pipe. `GENERIC_WRITE` would also ask
/// for `FILE_CREATE_PIPE_INSTANCE`, which the pipe's DACL does not grant.
pub const PIPE_CLIENT_ACCESS: u32 = FILE_GENERIC_READ | FILE_WRITE_DATA;

const PIPE_BUFFER_BYTES: u32 = 8192;
const CREATE_RETRY_MIN: Duration = Duration::from_millis(250);
const CREATE_RETRY_MAX: Duration = Duration::from_secs(30);
/// Longest a client may take, after connecting, to send its command line. Real clients write
/// it immediately; a silent one is dropped so it cannot hold the single instance.
pub const SERVER_READ_TIMEOUT: Duration = Duration::from_secs(2);
/// Longest the server waits to hand a reply over and for the client to close its end.
pub const SERVER_REPLY_TIMEOUT: Duration = Duration::from_secs(2);
/// Longest a client waits for the busy instance. It covers a slow command (the server waits
/// up to 4 s for the daemon thread) plus a misbehaving client ahead of it in the queue.
pub const CLIENT_BUSY_WAIT: Duration = Duration::from_secs(8);

/// Pipe name for a given user SID and session id.
#[must_use]
pub fn pipe_name_for(user_sid: &str, session_id: u32) -> String {
    format!("{PIPE_NAME_PREFIX}-{user_sid}-{session_id}")
}

/// Name of the calling user's pipe in the calling session. The daemon serves it and the CLI,
/// `spacewin --mcp` and `mcp/spacewin_mcp.py` connect to it.
pub fn pipe_name() -> Result<String, String> {
    let sid = identity::current_user_sid()
        .ok_or_else(|| "cannot determine the current user SID".to_owned())?;
    let session = identity::current_session_id()
        .ok_or_else(|| "cannot determine the current session id".to_owned())?;
    Ok(pipe_name_for(&sid, session))
}

/// Security descriptor of the pipe: owned by the daemon's user, protected DACL with one ACE
/// (that user, connect + read + write, no create-instance), Medium integrity label so a
/// Medium-integrity CLI reaches an elevated daemon while Low-integrity processes cannot read
/// or write.
fn pipe_sddl(user_sid: &str) -> String {
    format!("O:{user_sid}D:P(A;;{PIPE_CLIENT_ACCESS:#x};;;{user_sid})S:(ML;;NWNR;;;ME)")
}

pub struct SingleInstanceGuard {
    handle: HANDLE,
}

impl SingleInstanceGuard {
    pub fn acquire() -> Result<Self, String> {
        let name: Vec<u16> = MUTEX_NAME.encode_utf16().chain(std::iter::once(0)).collect();
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        if handle.is_null() {
            return Err("failed to create SpaceWin single-instance mutex".into());
        }
        let err = unsafe { GetLastError() };
        if err == ERROR_ALREADY_EXISTS {
            unsafe {
                CloseHandle(handle);
            }
            return Err("SpaceWin daemon is already running".into());
        }
        Ok(Self { handle })
    }
}

/// Whether a SpaceWin daemon holds the single-instance mutex in this session, checked without
/// creating it. A mutex created by an elevated daemon can refuse a non-elevated open; that
/// still means a daemon is running.
#[must_use]
pub fn daemon_running() -> bool {
    mutex_exists(MUTEX_NAME)
}

fn mutex_exists(name: &str) -> bool {
    let name: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let handle = unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, FALSE, name.as_ptr()) };
    if handle.is_null() {
        return unsafe { GetLastError() } == ERROR_ACCESS_DENIED;
    }
    unsafe {
        CloseHandle(handle);
    }
    true
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

pub struct IpcRequest {
    pub command: String,
    /// Process id of the pipe client, for audit log lines (`None` if Windows cannot say).
    pub client_pid: Option<u32>,
    pub reply: Sender<String>,
    /// The daemon must win this claim before running the command; see [`RequestClaim`].
    pub claim: RequestClaim,
}

/// How long a request thread waits for the daemon thread to pick a queued request up before
/// cancelling it (pipe IPC; the HTTP backend uses its own value).
pub const IPC_QUEUE_TIMEOUT: Duration = Duration::from_secs(4);
/// How long a pipe request thread keeps waiting once the daemon has started running the
/// request (the pipe clients block on the reply; the HTTP backend uses a much shorter value).
pub const DAEMON_RUN_TIMEOUT: Duration = Duration::from_secs(30);

const CLAIM_PENDING: u8 = 0;
const CLAIM_STARTED: u8 = 1;
const CLAIM_ABANDONED: u8 = 2;

/// Exactly-once hand-off between a thread waiting for a daemon reply and the daemon thread.
///
/// A request stays in the daemon's queue after its requester stops waiting. Without this, a
/// request that timed out was still executed later, so a client that retried a toggle applied
/// it twice. Now either the daemon starts the request ([`RequestClaim::start`]) or the requester
/// cancels it ([`RequestClaim::abandon`]), never both.
#[derive(Clone, Debug, Default)]
pub struct RequestClaim(Arc<AtomicU8>);

impl RequestClaim {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Daemon side: true if the request may run, false if its requester already gave up.
    #[must_use]
    pub fn start(&self) -> bool {
        self.0
            .compare_exchange(
                CLAIM_PENDING,
                CLAIM_STARTED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// Requester side: true if the daemon had not started the request and now never will.
    #[must_use]
    pub fn abandon(&self) -> bool {
        self.0
            .compare_exchange(
                CLAIM_PENDING,
                CLAIM_ABANDONED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }
}

/// Why no reply arrived in time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplyTimeout {
    /// The daemon never started the request and will not: nothing was applied.
    Cancelled,
    /// The daemon started the request but did not answer within `run_timeout`; it may have
    /// been applied.
    Unfinished,
}

/// Wait for the daemon's reply to a queued request: up to `queue_timeout` for it to be picked
/// up, then (if it was started) up to `run_timeout` more for it to finish.
pub fn wait_for_reply<T>(
    rx: &Receiver<T>,
    claim: &RequestClaim,
    queue_timeout: Duration,
    run_timeout: Duration,
) -> Result<T, ReplyTimeout> {
    match rx.recv_timeout(queue_timeout) {
        Ok(reply) => return Ok(reply),
        Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {}
    }
    if claim.abandon() {
        return Err(ReplyTimeout::Cancelled);
    }
    rx.recv_timeout(run_timeout)
        .map_err(|_| ReplyTimeout::Unfinished)
}

/// Audit line for a pipe command that can change state (SEC-19), or `None` for read-only verbs.
/// The client already passed the same-user, same-session check, so its PID is all that is
/// logged about it; arguments are left out.
#[must_use]
pub fn audit_line(command: &str, client_pid: Option<u32>) -> Option<String> {
    let verb = command.split_whitespace().next()?.to_ascii_lowercase();
    if matches!(
        verb.as_str(),
        "status" | "windows" | "displays" | "tree" | "hud-test"
    ) {
        return None;
    }
    let safe = verb.len() <= 32
        && verb
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    let pid = client_pid.map_or_else(|| "unknown".to_owned(), |p| p.to_string());
    Some(format!(
        "audit: transport=pipe pid={pid} user=self verb={}",
        if safe { verb.as_str() } else { "?" }
    ))
}

/// Process id of the client currently connected to `pipe`.
fn client_process_id(pipe: HANDLE) -> Option<u32> {
    let mut pid = 0u32;
    let ok = unsafe { GetNamedPipeClientProcessId(pipe, &mut pid) };
    (ok != 0 && pid != 0).then_some(pid)
}

/// The one server instance of a pipe. Reused for every client: disconnecting keeps the
/// instance (and so the name) alive. Opened for overlapped I/O so every wait has a deadline.
struct PipeInstance {
    handle: HANDLE,
    /// Manual-reset event for the instance's overlapped operations (one at a time).
    event: HANDLE,
}

/// Result of one overlapped operation on a [`PipeInstance`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IoOutcome {
    /// Completed; bytes transferred.
    Done(u32),
    /// Failed with this Win32 error.
    Failed(u32),
    /// The deadline passed; the operation was cancelled.
    TimedOut,
}

impl PipeInstance {
    /// Create the first and only instance of `name`. Fails when the security descriptor
    /// cannot be built or applied, and when the name already exists (another daemon of this
    /// user and session, or somebody squatting the name): there is no fallback to default
    /// security and no joining of an existing pipe.
    fn create(name: &str, user_sid: &str) -> Result<Self, String> {
        let name_w: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let sddl_w: Vec<u16> = pipe_sddl(user_sid)
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        let converted = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl_w.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                std::ptr::null_mut(),
            ) != 0
        };
        if !converted || sd.is_null() {
            return Err(format!(
                "cannot build the pipe security descriptor: {}",
                std::io::Error::last_os_error()
            ));
        }
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: FALSE,
        };
        let handle = unsafe {
            CreateNamedPipeW(
                name_w.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                PIPE_BUFFER_BYTES,
                PIPE_BUFFER_BYTES,
                0,
                &sa,
            )
        };
        let create_err = std::io::Error::last_os_error();
        unsafe {
            LocalFree(sd);
        }
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            return Err(format!("cannot create {name}: {create_err}"));
        }
        let event = unsafe { CreateEventW(std::ptr::null(), TRUE, FALSE, std::ptr::null()) };
        if event.is_null() {
            let err = std::io::Error::last_os_error();
            unsafe {
                CloseHandle(handle);
            }
            return Err(format!("cannot create the pipe I/O event: {err}"));
        }
        Ok(Self { handle, event })
    }

    /// Run one overlapped operation, started by `start`, and wait for it until `deadline`
    /// (`None`: no limit). On timeout the operation is cancelled and reaped before returning,
    /// so the kernel no longer refers to the `OVERLAPPED` or the caller's buffer.
    fn overlapped(
        &self,
        deadline: Option<Instant>,
        start: impl FnOnce(*mut OVERLAPPED) -> BOOL,
    ) -> IoOutcome {
        // SAFETY: OVERLAPPED is plain data; all-zero is its documented initial state.
        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        ov.hEvent = self.event;
        if start(&mut ov) == 0 {
            let err = unsafe { GetLastError() };
            if err != ERROR_IO_PENDING {
                return IoOutcome::Failed(err);
            }
            let wait_ms = deadline.map_or(INFINITE, |d| {
                let left = d.saturating_duration_since(Instant::now()).as_millis();
                u32::try_from(left)
                    .unwrap_or(INFINITE - 1)
                    .min(INFINITE - 1)
            });
            if unsafe { WaitForSingleObject(self.event, wait_ms) } != WAIT_OBJECT_0 {
                let mut n = 0u32;
                let done = unsafe {
                    CancelIoEx(self.handle, &ov);
                    // Waits for the cancellation, or for a completion that raced it.
                    GetOverlappedResult(self.handle, &ov, &mut n, TRUE) != 0
                };
                return if done {
                    IoOutcome::Done(n)
                } else {
                    IoOutcome::TimedOut
                };
            }
        }
        let mut n = 0u32;
        if unsafe { GetOverlappedResult(self.handle, &ov, &mut n, FALSE) } != 0 {
            IoOutcome::Done(n)
        } else {
            IoOutcome::Failed(unsafe { GetLastError() })
        }
    }

    /// Block until a client is connected to the instance.
    fn wait_for_client(&self) -> bool {
        matches!(
            self.overlapped(None, |ov| unsafe { ConnectNamedPipe(self.handle, ov) }),
            // ERROR_PIPE_CONNECTED: the client connected before ConnectNamedPipe ran.
            IoOutcome::Done(_) | IoOutcome::Failed(ERROR_PIPE_CONNECTED)
        )
    }

    /// Read one command line from the connected client. `None` when the client did not send
    /// a complete line by `deadline`; at end of input or on a read error, what arrived so far.
    fn read_line(&self, deadline: Instant) -> Option<String> {
        let mut buf = [0u8; 4096];
        let mut acc = Vec::new();
        loop {
            let len = buf.len() as u32;
            let ptr = buf.as_mut_ptr();
            match self.overlapped(Some(deadline), |ov| unsafe {
                ReadFile(self.handle, ptr, len, std::ptr::null_mut(), ov)
            }) {
                IoOutcome::Done(0) | IoOutcome::Failed(_) => break,
                IoOutcome::Done(n) => {
                    acc.extend_from_slice(&buf[..n as usize]);
                    if acc.contains(&b'\n') || acc.len() >= 65_536 {
                        break;
                    }
                }
                IoOutcome::TimedOut => return None,
            }
        }
        Some(String::from_utf8_lossy(&acc).trim().to_owned())
    }

    /// Write all of `data` to the client by `deadline`; `false` if it could not.
    fn write_all(&self, mut data: &[u8], deadline: Instant) -> bool {
        while !data.is_empty() {
            let len = u32::try_from(data.len()).unwrap_or(u32::MAX);
            match self.overlapped(Some(deadline), |ov| unsafe {
                WriteFile(self.handle, data.as_ptr(), len, std::ptr::null_mut(), ov)
            }) {
                IoOutcome::Done(n) if n > 0 => data = &data[(n as usize).min(data.len())..],
                _ => return false,
            }
        }
        true
    }

    /// Wait until the client has closed its end, at most until `deadline`.
    /// `DisconnectNamedPipe` discards a reply the client has not read yet; unlike
    /// `FlushFileBuffers`, this wait cannot be stretched forever by a client that never reads.
    fn wait_for_close(&self, deadline: Instant) {
        let mut scratch = [0u8; 256];
        loop {
            let ptr = scratch.as_mut_ptr();
            let len = scratch.len() as u32;
            match self.overlapped(Some(deadline), |ov| unsafe {
                ReadFile(self.handle, ptr, len, std::ptr::null_mut(), ov)
            }) {
                // Extra bytes after the command line are ignored.
                IoOutcome::Done(n) if n > 0 => {}
                _ => return,
            }
        }
    }

    /// Drop the current client (if any) and make the instance ready for the next one.
    fn disconnect(&self) {
        unsafe {
            let _ = DisconnectNamedPipe(self.handle);
        }
    }
}

impl Drop for PipeInstance {
    fn drop(&mut self) {
        unsafe {
            let _ = DisconnectNamedPipe(self.handle);
            let _ = CloseHandle(self.handle);
            let _ = CloseHandle(self.event);
        }
    }
}

enum ClientRejection {
    /// The client is not the daemon's user in the daemon's session (or cannot be identified).
    Denied(String),
    /// The server thread could not drop the client's identity again and must stop.
    RevertFailed,
}

/// Check that the client connected to `pipe` is `user_sid` in `session_id`. The client's
/// token is read by impersonating it for an instant; the pipe must have been read from first.
fn authorize_client(pipe: HANDLE, user_sid: &str, session_id: u32) -> Result<(), ClientRejection> {
    let (client_sid, client_session) = unsafe {
        if ImpersonateNamedPipeClient(pipe) == 0 {
            return Err(ClientRejection::Denied(format!(
                "client identity unavailable: {}",
                std::io::Error::last_os_error()
            )));
        }
        let mut token: HANDLE = std::ptr::null_mut();
        let opened = OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token) != 0;
        let open_err = std::io::Error::last_os_error();
        if RevertToSelf() == 0 {
            if opened {
                CloseHandle(token);
            }
            return Err(ClientRejection::RevertFailed);
        }
        if !opened {
            return Err(ClientRejection::Denied(format!(
                "client token unavailable: {open_err}"
            )));
        }
        let ids = (
            identity::token_user_sid(token),
            identity::token_session_id(token),
        );
        CloseHandle(token);
        ids
    };
    match (client_sid, client_session) {
        (Some(sid), Some(session)) if identity::same_sid(&sid, user_sid) && session == session_id => {
            Ok(())
        }
        (Some(sid), Some(session)) => Err(ClientRejection::Denied(format!(
            "client {sid} in session {session} is not the daemon's user and session"
        ))),
        _ => Err(ClientRejection::Denied("client identity unreadable".into())),
    }
}

fn create_instance_with_backoff(name: &str, user_sid: &str) -> PipeInstance {
    let mut delay = CREATE_RETRY_MIN;
    let mut last_logged = String::new();
    loop {
        match PipeInstance::create(name, user_sid) {
            Ok(pipe) => {
                if !last_logged.is_empty() {
                    sw_log!("Named Pipe IPC recovered: listening on {name}");
                }
                return pipe;
            }
            Err(err) => {
                if err != last_logged {
                    sw_log!(
                        "Named Pipe IPC unavailable ({err}); CLI commands cannot reach this daemon until it succeeds, retrying with backoff"
                    );
                    last_logged = err;
                }
                thread::sleep(delay);
                delay = (delay * 2).min(CREATE_RETRY_MAX);
            }
        }
    }
}

/// Serve `name` until `handle` returns `None`. `handle` gets one command line per client,
/// only after the client was verified to be `user_sid` in `session_id`.
fn run_pipe_server(
    name: &str,
    user_sid: &str,
    session_id: u32,
    mut handle: impl FnMut(String, Option<u32>) -> Option<String>,
) {
    let pipe = create_instance_with_backoff(name, user_sid);
    loop {
        if !pipe.wait_for_client() {
            // For example ERROR_NO_DATA: the client connected and went away again.
            pipe.disconnect();
            thread::sleep(Duration::from_millis(20));
            continue;
        }
        let Some(cmd) = pipe.read_line(Instant::now() + SERVER_READ_TIMEOUT) else {
            // Connected but sent no complete line in time: drop it so the next client gets in.
            pipe.disconnect();
            continue;
        };
        let mut response = if cmd.is_empty() {
            "{\"ok\":false,\"error\":\"empty command\"}".to_owned()
        } else {
            match authorize_client(pipe.handle, user_sid, session_id) {
                Ok(()) => match handle(cmd, client_process_id(pipe.handle)) {
                    Some(resp) => resp,
                    None => break,
                },
                Err(ClientRejection::Denied(why)) => {
                    sw_log!("Named Pipe IPC: rejected a command ({why})");
                    "{\"ok\":false,\"error\":\"access denied: the pipe only serves its own user and session\"}"
                        .to_owned()
                }
                Err(ClientRejection::RevertFailed) => {
                    sw_log!("Named Pipe IPC: RevertToSelf failed; stopping the IPC thread");
                    break;
                }
            }
        };
        if !response.ends_with('\n') {
            response.push('\n');
        }
        let deadline = Instant::now() + SERVER_REPLY_TIMEOUT;
        if pipe.write_all(response.as_bytes(), deadline) {
            pipe.wait_for_close(deadline);
        }
        pipe.disconnect();
    }
}

/// Spawn the background Named Pipe listener thread. Every incoming CLI command wakes `notify_hwnd`
/// via `PostMessageW(notify_hwnd, WM_IPC_WAKE, 0, 0)` for immediate execution on the daemon thread.
pub fn spawn_ipc_server(notify_hwnd: HWND) -> Receiver<IpcRequest> {
    let (tx, rx) = mpsc::channel::<IpcRequest>();
    let hwnd_raw = notify_hwnd as isize;

    thread::Builder::new()
        .name("spacewin-ipc".into())
        .spawn(move || {
            let (Some(user_sid), Some(session_id)) =
                (identity::current_user_sid(), identity::current_session_id())
            else {
                sw_log!(
                    "Named Pipe IPC disabled: cannot determine the daemon's user SID and session id"
                );
                return;
            };
            let name = pipe_name_for(&user_sid, session_id);
            run_pipe_server(&name, &user_sid, session_id, |command, client_pid| {
                let (reply_tx, reply_rx) = mpsc::channel::<String>();
                let claim = RequestClaim::new();
                tx.send(IpcRequest {
                    command,
                    client_pid,
                    reply: reply_tx,
                    claim: claim.clone(),
                })
                .ok()?;
                unsafe {
                    let _ = PostMessageW(hwnd_raw as HWND, WM_IPC_WAKE, 0, 0);
                }
                Some(
                    match wait_for_reply(&reply_rx, &claim, IPC_QUEUE_TIMEOUT, DAEMON_RUN_TIMEOUT) {
                        Ok(reply) => reply,
                        Err(ReplyTimeout::Cancelled) => "{\"ok\":false,\"error\":\"daemon timeout\",\"applied\":false,\"message\":\"the daemon was busy; the command was cancelled and not applied\"}".into(),
                        Err(ReplyTimeout::Unfinished) => "{\"ok\":false,\"error\":\"daemon timeout\",\"applied\":null,\"message\":\"the daemon started the command but did not finish in time; check status before retrying\"}".into(),
                    },
                )
            });
        })
        .expect("failed to spawn SpaceWin IPC thread");

    rx
}

/// Open the client end of `name`. While the server's single instance is busy with another
/// client (`ERROR_PIPE_BUSY`), wait for it with `WaitNamedPipeW` for up to
/// [`CLIENT_BUSY_WAIT`]. A missing pipe is reported at once: the daemon keeps its instance
/// for its whole lifetime, so the name only disappears when no daemon is running.
fn open_waiting(name: &str) -> Result<File, String> {
    let deadline = Instant::now() + CLIENT_BUSY_WAIT;
    let name_w: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    loop {
        match OpenOptions::new()
            .access_mode(PIPE_CLIENT_ACCESS)
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(name)
        {
            Ok(file) => return Ok(file),
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(format!(
                        "SpaceWin daemon busy ({name}): no free pipe instance within {}s",
                        CLIENT_BUSY_WAIT.as_secs()
                    ));
                }
                // 0 would mean "the server's default wait"; u32::MAX would mean forever.
                let ms = u32::try_from(left.as_millis())
                    .unwrap_or(u32::MAX - 1)
                    .clamp(1, u32::MAX - 1);
                if unsafe { WaitNamedPipeW(name_w.as_ptr(), ms) } == 0 {
                    // Timed out (checked above on the next round) or the pipe went away (the
                    // next open says so). Pause briefly so this can never spin.
                    thread::sleep(Duration::from_millis(10));
                }
            }
            Err(e) => return Err(format!("SpaceWin daemon not running ({name}): {e}")),
        }
    }
}

/// Open the client end of `name` and make sure the server is `expected_owner_sid`.
///
/// `SECURITY_IDENTIFICATION` stops whoever serves the pipe from impersonating the caller, and
/// the owner check stops a pipe created by another account under our name from receiving
/// commands or feeding back forged replies.
fn open_verified(name: &str, expected_owner_sid: &str) -> Result<File, String> {
    let file = open_waiting(name)?;
    match identity::handle_owner_sid(file.as_raw_handle()) {
        Some(owner) if identity::same_sid(&owner, expected_owner_sid) => Ok(file),
        Some(owner) => Err(format!(
            "refusing to use {name}: it is owned by {owner}, not by the current user"
        )),
        None => Err(format!("refusing to use {name}: cannot read the pipe owner")),
    }
}

fn send_command_to(name: &str, expected_owner_sid: &str, command: &str) -> Result<String, String> {
    let mut file = open_verified(name, expected_owner_sid)?;

    writeln!(file, "{command}").map_err(|e| format!("failed to write command: {e}"))?;
    file.flush().map_err(|e| format!("failed to flush pipe: {e}"))?;

    let mut reader = BufReader::new(file);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|e| format!("failed to read reply: {e}"))?;
    Ok(line.trim().to_owned())
}

/// Client call: send one command line to the running SpaceWin daemon of the current user and
/// session via Named Pipe.
pub fn send_command(command: &str) -> Result<String, String> {
    let sid = identity::current_user_sid()
        .ok_or_else(|| "cannot determine the current user SID".to_owned())?;
    send_command_to(&pipe_name()?, &sid, command)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[test]
    fn mutex_exists_sees_a_named_mutex_only_while_it_is_open() {
        let name = format!(r"Local\SpaceWin_test-mutex-{}", std::process::id());
        assert!(!mutex_exists(&name));
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, wide.as_ptr()) };
        assert!(!handle.is_null());
        assert!(mutex_exists(&name));
        unsafe {
            CloseHandle(handle);
        }
        assert!(!mutex_exists(&name));
    }

    #[test]
    fn mutating_pipe_verbs_are_audited_without_arguments() {
        assert_eq!(audit_line("status", Some(7)), None);
        assert_eq!(audit_line("  Windows ", Some(7)), None);
        assert_eq!(audit_line("", Some(7)), None);
        assert_eq!(
            audit_line("float-remember some-app.exe", Some(42)).as_deref(),
            Some("audit: transport=pipe pid=42 user=self verb=float-remember")
        );
        assert_eq!(
            audit_line("quit", None).as_deref(),
            Some("audit: transport=pipe pid=unknown user=self verb=quit")
        );
        assert_eq!(
            audit_line("we\u{1b}ird", Some(1)).as_deref(),
            Some("audit: transport=pipe pid=1 user=self verb=?")
        );
    }

    use windows_sys::Win32::Security::Authorization::ConvertSecurityDescriptorToStringSecurityDescriptorW;
    use windows_sys::Win32::Security::{
        DACL_SECURITY_INFORMATION, GetKernelObjectSecurity, OWNER_SECURITY_INFORMATION,
    };

    /// A pipe name no daemon uses, unique per test.
    fn test_pipe_name(tag: &str) -> String {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        format!(
            r"\\.\pipe\SpaceWin_test-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        )
    }

    fn me() -> (String, u32) {
        (
            identity::current_user_sid().expect("user SID"),
            identity::current_session_id().expect("session id"),
        )
    }

    /// Serve `name` on a thread, echoing commands, until the command `stop` arrives.
    fn spawn_echo_server(name: &str, sid: &str, session: u32) -> thread::JoinHandle<Vec<String>> {
        let (name, sid) = (name.to_owned(), sid.to_owned());
        thread::spawn(move || {
            let mut seen = Vec::new();
            run_pipe_server(&name, &sid, session, |cmd, client_pid| {
                // The clients in these tests are this process.
                if client_pid == Some(std::process::id()) {
                    seen.push(cmd.clone());
                } else {
                    seen.push(format!("unexpected client pid {client_pid:?}"));
                }
                (cmd != "stop").then(|| format!("{{\"ok\":true,\"echo\":\"{cmd}\"}}"))
            });
            seen
        })
    }

    fn wait_until_served(name: &str, sid: &str) {
        for _ in 0..200 {
            if open_verified(name, sid).is_ok() {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("test pipe {name} never came up");
    }

    /// Retry while the single instance is busy with the previous client.
    fn send_retrying(name: &str, sid: &str, command: &str) -> Result<String, String> {
        let mut last = Err("not attempted".to_owned());
        for _ in 0..200 {
            last = send_command_to(name, sid, command);
            match &last {
                Err(e) if e.contains("daemon not running") => {
                    thread::sleep(Duration::from_millis(10));
                }
                _ => break,
            }
        }
        last
    }

    #[test]
    fn pipe_name_is_scoped_to_user_and_session() {
        let (sid, session) = me();
        let name = pipe_name().expect("pipe name");
        assert_eq!(name, format!(r"\\.\pipe\SpaceWin_v1-{sid}-{session}"));
        assert_ne!(name, pipe_name_for(&sid, session + 1));
        assert_ne!(name, pipe_name_for("S-1-5-18", session));
    }

    #[test]
    fn pipe_security_descriptor_grants_only_the_owner_connect_rights() {
        let sddl = pipe_sddl("S-1-5-21-1-2-3-1001");
        assert_eq!(
            sddl,
            "O:S-1-5-21-1-2-3-1001D:P(A;;0x12008b;;;S-1-5-21-1-2-3-1001)S:(ML;;NWNR;;;ME)"
        );
        // FILE_GENERIC_READ | FILE_WRITE_DATA: no FILE_CREATE_PIPE_INSTANCE (0x4), no WRITE_DAC.
        assert_eq!(PIPE_CLIENT_ACCESS & 0x4, 0);
        assert_eq!(PIPE_CLIENT_ACCESS & 0x0004_0000, 0);
        for broad in ["AU", "WD", "BU", "IU", "GA", "GW", "GRGW"] {
            assert!(!sddl.contains(broad), "{broad} in {sddl}");
        }
    }

    #[test]
    fn same_user_client_round_trips_and_owner_is_verified() {
        let (sid, session) = me();
        let name = test_pipe_name("roundtrip");
        let server = spawn_echo_server(&name, &sid, session);
        wait_until_served(&name, &sid);

        let reply = send_retrying(&name, &sid, "status").expect("reply");
        assert_eq!(reply, r#"{"ok":true,"echo":"status"}"#);
        // The same instance serves the next client.
        let reply = send_retrying(&name, &sid, "windows").expect("second reply");
        assert_eq!(reply, r#"{"ok":true,"echo":"windows"}"#);

        // A client that expects a different owner refuses the pipe before sending anything.
        let mut refused = Err(String::new());
        for _ in 0..200 {
            refused = send_command_to(&name, "S-1-5-18", "quit");
            if matches!(&refused, Err(e) if e.contains("refusing to use")) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let err = refused.expect_err("foreign-owned pipe must be refused");
        assert!(err.contains("refusing to use") && err.contains(&sid), "{err}");

        let _ = send_retrying(&name, &sid, "stop");
        let seen = server.join().expect("server thread");
        assert_eq!(seen, ["status", "windows", "stop"]);
    }

    #[test]
    fn concurrent_clients_wait_for_the_busy_instance() {
        let (sid, session) = me();
        let name = test_pipe_name("busy");
        let (n, s) = (name.clone(), sid.clone());
        let server = thread::spawn(move || {
            let mut served = 0u32;
            run_pipe_server(&n, &s, session, |cmd, _| {
                // Hold the single instance so the other clients find it busy.
                thread::sleep(Duration::from_millis(30));
                served += 1;
                (cmd != "stop").then(|| format!("{{\"ok\":true,\"echo\":\"{cmd}\"}}"))
            });
            served
        });
        wait_until_served(&name, &sid);

        // No retry loop here: every client must get through on its first call.
        let clients: Vec<_> = (0..6)
            .map(|i| {
                let (n, s) = (name.clone(), sid.clone());
                thread::spawn(move || send_command_to(&n, &s, &format!("c{i}")))
            })
            .collect();
        for (i, c) in clients.into_iter().enumerate() {
            let reply = c
                .join()
                .expect("client thread")
                .expect("busy pipe must be waited for");
            assert_eq!(reply, format!("{{\"ok\":true,\"echo\":\"c{i}\"}}"));
        }
        let _ = send_command_to(&name, &sid, "stop");
        assert_eq!(server.join().expect("server thread"), 7);
    }

    #[test]
    fn silent_client_cannot_hold_the_pipe() {
        let (sid, session) = me();
        let name = test_pipe_name("silent");
        let server = spawn_echo_server(&name, &sid, session);
        wait_until_served(&name, &sid);

        // Connects and never writes: the server drops it after SERVER_READ_TIMEOUT.
        let silent = open_verified(&name, &sid).expect("silent client connects");
        let started = Instant::now();
        let reply = send_command_to(&name, &sid, "status").expect("served after the timeout");
        assert_eq!(reply, r#"{"ok":true,"echo":"status"}"#);
        assert!(
            started.elapsed() < CLIENT_BUSY_WAIT,
            "{:?}",
            started.elapsed()
        );
        drop(silent);

        let _ = send_command_to(&name, &sid, "stop");
        assert_eq!(server.join().expect("server thread"), ["status", "stop"]);
    }

    #[test]
    fn client_from_another_session_or_user_is_rejected() {
        let (sid, session) = me();

        // The server expects another session: our client is the right user, wrong session.
        let name = test_pipe_name("session");
        let (n, s) = (name.clone(), sid.clone());
        let server = thread::spawn(move || {
            let mut calls = 0u32;
            let pipe = PipeInstance::create(&n, &s).expect("create");
            let mut handled = 0;
            while handled < 2 {
                assert!(pipe.wait_for_client());
                let cmd = pipe
                    .read_line(Instant::now() + SERVER_READ_TIMEOUT)
                    .unwrap_or_default();
                if cmd.is_empty() {
                    // The readiness probe connects and leaves without a command.
                    pipe.disconnect();
                    continue;
                }
                handled += 1;
                let verdict = match cmd.as_str() {
                    "wrong-session" => authorize_client(pipe.handle, &s, session + 1),
                    _ => authorize_client(pipe.handle, "S-1-5-18", session),
                };
                let reply = match verdict {
                    Ok(()) => {
                        calls += 1;
                        "accepted\n"
                    }
                    Err(ClientRejection::Denied(_)) => "denied\n",
                    Err(ClientRejection::RevertFailed) => "revert-failed\n",
                };
                let deadline = Instant::now() + SERVER_REPLY_TIMEOUT;
                if pipe.write_all(reply.as_bytes(), deadline) {
                    pipe.wait_for_close(deadline);
                }
                pipe.disconnect();
            }
            calls
        });
        wait_until_served(&name, &sid);
        assert_eq!(send_retrying(&name, &sid, "wrong-session").unwrap(), "denied");
        assert_eq!(send_retrying(&name, &sid, "wrong-user").unwrap(), "denied");
        assert_eq!(server.join().expect("server thread"), 0);
    }

    #[test]
    fn name_cannot_be_squatted_or_joined_while_served() {
        let (sid, _) = me();
        let name = test_pipe_name("squat");
        let first = PipeInstance::create(&name, &sid).expect("first instance");

        // A second server instance is refused, with and without FILE_FLAG_FIRST_PIPE_INSTANCE.
        assert!(PipeInstance::create(&name, &sid).is_err());
        let name_w: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let second = unsafe {
            CreateNamedPipeW(
                name_w.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                8,
                PIPE_BUFFER_BYTES,
                PIPE_BUFFER_BYTES,
                0,
                std::ptr::null(),
            )
        };
        assert_eq!(second, INVALID_HANDLE_VALUE);

        // GENERIC_WRITE asks for FILE_CREATE_PIPE_INSTANCE, which the DACL withholds even
        // from the pipe's own user.
        let generic = OpenOptions::new().read(true).write(true).open(&name);
        assert_eq!(
            generic.expect_err("GENERIC_WRITE must be denied").raw_os_error(),
            Some(5)
        );

        // Disconnecting keeps the name: it is still taken afterwards.
        first.disconnect();
        assert!(PipeInstance::create(&name, &sid).is_err());
        drop(first);
        // Once the server is gone the name is free again.
        drop(PipeInstance::create(&name, &sid).expect("recreate after close"));
    }

    #[test]
    fn created_pipe_carries_the_restricted_descriptor() {
        let (sid, _) = me();
        let name = test_pipe_name("sd");
        let pipe = PipeInstance::create(&name, &sid).expect("create");
        assert_eq!(
            identity::handle_owner_sid(pipe.handle).as_deref(),
            Some(sid.as_str())
        );

        let sddl = unsafe {
            let mut buf = [0u64; 64];
            let mut needed = 0u32;
            let info = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
            assert_ne!(
                GetKernelObjectSecurity(
                    pipe.handle,
                    info,
                    buf.as_mut_ptr().cast(),
                    size_of_val(&buf) as u32,
                    &mut needed,
                ),
                0
            );
            let mut text: *mut u16 = std::ptr::null_mut();
            assert_ne!(
                ConvertSecurityDescriptorToStringSecurityDescriptorW(
                    buf.as_mut_ptr().cast(),
                    SDDL_REVISION_1,
                    info,
                    &mut text,
                    std::ptr::null_mut(),
                ),
                0
            );
            let mut len = 0usize;
            while *text.add(len) != 0 {
                len += 1;
            }
            let out = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
            LocalFree(text.cast());
            out
        };
        // Exactly one ACE, for the creating user, on a protected DACL.
        assert!(sddl.starts_with(&format!("O:{sid}")), "{sddl}");
        assert!(sddl.contains("D:P(A;;"), "{sddl}");
        assert_eq!(sddl.matches("(A;").count(), 1, "{sddl}");
        assert!(sddl.ends_with(&format!(";;;{sid})")), "{sddl}");
    }

    #[test]
    fn timed_out_request_is_cancelled_not_run_later() {
        let (_tx, rx) = mpsc::channel::<String>();
        let claim = RequestClaim::new();
        let daemon_side = claim.clone();
        let waited = wait_for_reply(&rx, &claim, Duration::from_millis(20), DAEMON_RUN_TIMEOUT);
        assert_eq!(waited, Err(ReplyTimeout::Cancelled));
        // The daemon drains its queue later: the request must not run.
        assert!(!daemon_side.start());
    }

    #[test]
    fn started_request_is_waited_for_past_the_queue_timeout() {
        let (tx, rx) = mpsc::channel::<String>();
        let claim = RequestClaim::new();
        let daemon_side = claim.clone();
        assert!(daemon_side.start());
        let worker = thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            tx.send("done".into()).unwrap();
        });
        let waited = wait_for_reply(
            &rx,
            &claim,
            Duration::from_millis(10),
            Duration::from_secs(5),
        );
        assert_eq!(waited, Ok("done".to_owned()));
        assert!(!claim.abandon());
        worker.join().unwrap();
    }

    #[test]
    fn started_request_that_never_answers_is_reported_unfinished() {
        let (_tx, rx) = mpsc::channel::<String>();
        let claim = RequestClaim::new();
        assert!(claim.clone().start());
        let waited = wait_for_reply(
            &rx,
            &claim,
            Duration::from_millis(10),
            Duration::from_millis(20),
        );
        assert_eq!(waited, Err(ReplyTimeout::Unfinished));
    }
}
