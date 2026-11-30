//! Single-instance mutex and local Named Pipe IPC (`\\.\pipe\SpaceWin_v1`).

use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::mem::size_of;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, FALSE, GetLastError, HANDLE, HWND, INVALID_HANDLE_VALUE,
    LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows_sys::Win32::Storage::FileSystem::{
    FlushFileBuffers, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

pub const PIPE_NAME: &str = r"\\.\pipe\SpaceWin_v1";
pub const MUTEX_NAME: &str = r"Local\SpaceWinDaemonMutex_v1";
pub const WM_IPC_WAKE: u32 = WM_APP + 11;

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
    pub reply: Sender<String>,
}

/// Spawn the background Named Pipe listener thread. Every incoming CLI command wakes `notify_hwnd`
/// via `PostMessageW(notify_hwnd, WM_IPC_WAKE, 0, 0)` for immediate execution on the daemon thread.
pub fn spawn_ipc_server(notify_hwnd: HWND) -> Receiver<IpcRequest> {
    let (tx, rx) = mpsc::channel::<IpcRequest>();
    let hwnd_raw = notify_hwnd as isize;

    thread::Builder::new()
        .name("spacewin-ipc".into())
        .spawn(move || {
            let pipe_w: Vec<u16> = PIPE_NAME.encode_utf16().chain(std::iter::once(0)).collect();
            // Allow Medium-IL CLI / Raycast scripts to talk to an elevated SpaceWin daemon cleanly.
            let sddl_w: Vec<u16> = "D:(A;;GRGW;;;AU)S:(ML;;NW;;;ME)\0".encode_utf16().collect();
            let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            let has_sd = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl_w.as_ptr(),
                    SDDL_REVISION_1,
                    &mut sd,
                    std::ptr::null_mut(),
                ) != 0
            };
            let sa = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: if has_sd { sd } else { std::ptr::null_mut() },
                bInheritHandle: FALSE,
            };
            let sa_ptr = if has_sd {
                &sa as *const SECURITY_ATTRIBUTES
            } else {
                std::ptr::null()
            };

            loop {
                let pipe = unsafe {
                    CreateNamedPipeW(
                        pipe_w.as_ptr(),
                        PIPE_ACCESS_DUPLEX,
                        PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                        8,
                        8192,
                        8192,
                        0,
                        sa_ptr,
                    )
                };
                if pipe == INVALID_HANDLE_VALUE || pipe.is_null() {
                    thread::sleep(Duration::from_millis(250));
                    continue;
                }

                let connected = unsafe { ConnectNamedPipe(pipe, std::ptr::null_mut()) };
                let last_err = unsafe { GetLastError() };
                // ERROR_PIPE_CONNECTED (535) means client connected before ConnectNamedPipe ran.
                if connected != 0 || last_err == 535 {
                    let cmd = read_pipe_line(pipe);
                    let response = if cmd.is_empty() {
                        "{\"ok\":false,\"error\":\"empty command\"}\n".to_owned()
                    } else {
                        let (reply_tx, reply_rx) = mpsc::channel::<String>();
                        if tx
                            .send(IpcRequest {
                                command: cmd,
                                reply: reply_tx,
                            })
                            .is_err()
                        {
                            unsafe {
                                DisconnectNamedPipe(pipe);
                                CloseHandle(pipe);
                            }
                            break;
                        }
                        unsafe {
                            let _ = PostMessageW(hwnd_raw as HWND, WM_IPC_WAKE, 0, 0);
                        }
                        let mut resp = reply_rx
                            .recv_timeout(Duration::from_secs(4))
                            .unwrap_or_else(|_| "{\"ok\":false,\"error\":\"daemon timeout\"}".into());
                        if !resp.ends_with('\n') {
                            resp.push('\n');
                        }
                        resp
                    };
                    write_pipe_all(pipe, response.as_bytes());
                    unsafe {
                        let _ = FlushFileBuffers(pipe);
                        let _ = DisconnectNamedPipe(pipe);
                    }
                }
                unsafe {
                    let _ = CloseHandle(pipe);
                }
            }
            if has_sd && !sd.is_null() {
                unsafe {
                    LocalFree(sd.cast());
                }
            }
        })
        .expect("failed to spawn SpaceWin IPC thread");

    rx
}

fn read_pipe_line(pipe: HANDLE) -> String {
    let mut buf = [0u8; 4096];
    let mut acc = Vec::new();
    loop {
        let mut read: u32 = 0;
        let ok = unsafe {
            ReadFile(
                pipe,
                buf.as_mut_ptr(),
                buf.len() as u32,
                &mut read,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 || read == 0 {
            break;
        }
        acc.extend_from_slice(&buf[..read as usize]);
        if acc.contains(&b'\n') || acc.len() >= 65_536 {
            break;
        }
    }
    String::from_utf8_lossy(&acc).trim().to_owned()
}

fn write_pipe_all(pipe: HANDLE, mut data: &[u8]) {
    while !data.is_empty() {
        let mut written: u32 = 0;
        let ok = unsafe {
            WriteFile(
                pipe,
                data.as_ptr(),
                data.len() as u32,
                &mut written,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 || written == 0 {
            break;
        }
        data = &data[written as usize..];
    }
}

/// Client call: send one command line to the running SpaceWin daemon via Named Pipe.
pub fn send_command(command: &str) -> Result<String, String> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(PIPE_NAME)
        .map_err(|e| format!("SpaceWin daemon not running ({PIPE_NAME}): {e}"))?;

    writeln!(file, "{command}").map_err(|e| format!("failed to write command: {e}"))?;
    file.flush().map_err(|e| format!("failed to flush pipe: {e}"))?;

    let mut reader = BufReader::new(file);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|e| format!("failed to read reply: {e}"))?;
    Ok(line.trim().to_owned())
}
