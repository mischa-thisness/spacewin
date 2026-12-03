//! Per-user local Bearer token for the embedded HTTP MCP / REST / SSE server.
//!
//! Loopback is shared by every user, session and sandboxed process on the machine, so the HTTP
//! server authenticates loopback callers too. When no `agent_remote_token` / `SPACEWIN_MCP_TOKEN`
//! is configured, the daemon generates a random 256-bit token on first run and stores it in
//! `%USERPROFILE%\.local\state\spacewin\agent-token` (override: `SPACEWIN_MCP_TOKEN_FILE`).
//!
//! The file is created with a protected DACL (current user, SYSTEM and Administrators only) and a
//! Medium mandatory label with no-read-up, so other accounts and Low-integrity processes cannot
//! read it, while the user's own Medium-integrity MCP clients can, even when the daemon runs
//! elevated. `spacewin --mcp`, `spacewin --mcp-config` and `mcp/spacewin_mcp.py` read the same file.
//!
//! An elevated process ignores `SPACEWIN_MCP_TOKEN_FILE` and creates or rewrites the file only
//! through handles checked by [`crate::win32::fs_guard`] (no temporary file, hard link or delete).

use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::os::windows::io::FromRawHandle;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use windows_sys::Win32::Foundation::{GENERIC_WRITE, INVALID_HANDLE_VALUE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
};
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OPEN_REPARSE_POINT,
};

use crate::config;
use crate::win32::fs_guard;

/// File name of the per-user token inside the SpaceWin state directory.
pub const TOKEN_FILE_NAME: &str = "agent-token";

const TOKEN_BYTES: usize = 32;
const MIN_TOKEN_CHARS: usize = 32;
const MAX_TOKEN_CHARS: usize = 512;

/// Path of the per-user token file (`SPACEWIN_MCP_TOKEN_FILE` overrides the default location,
/// except in an elevated process).
#[must_use]
pub fn token_path() -> PathBuf {
    if !fs_guard::active()
        && let Ok(explicit) = std::env::var("SPACEWIN_MCP_TOKEN_FILE")
        && !explicit.trim().is_empty()
    {
        return PathBuf::from(explicit.trim());
    }
    config::state_dir().join(TOKEN_FILE_NAME)
}

/// Read an existing token. Returns `None` when the file is missing, unreadable or not a
/// well-formed token (so a truncated or tampered file is never used as a credential).
#[must_use]
pub fn read_token(path: &Path) -> Option<String> {
    let mut raw = String::new();
    fs_guard::open(path, File::options().read(true))
        .ok()?
        .take(MAX_TOKEN_CHARS as u64 + 16)
        .read_to_string(&mut raw)
        .ok()?;
    let token = raw.trim();
    is_well_formed(token).then(|| token.to_owned())
}

fn is_well_formed(token: &str) -> bool {
    (MIN_TOKEN_CHARS..=MAX_TOKEN_CHARS).contains(&token.len())
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~'))
}

/// Return the per-user token, generating and storing a fresh random one when none exists yet.
///
/// Safe against concurrent first runs (daemon and CLI racing): the file is written under a
/// temporary name and published with a no-replace hard link, so every process ends up with the
/// same token.
pub fn load_or_create(path: &Path) -> Result<String, String> {
    if let Some(token) = read_token_settled(path) {
        return Ok(token);
    }
    if fs_guard::active() {
        return create_guarded(path);
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }
    // A file that is still present here stayed malformed through `read_token_settled`: replace
    // it. A missing file is left alone so a token published by a concurrent first run survives.
    if path.exists() && read_token(path).is_none() {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                return Err(format!("failed to replace malformed {}: {e}", path.display()));
            }
        }
    }

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let token = generate_token()?;
    let mut tmp_name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| TOKEN_FILE_NAME.into());
    tmp_name.push(format!(
        ".{}-{}.tmp",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let tmp = path.with_file_name(tmp_name);
    let _ = fs::remove_file(&tmp);
    write_private_file(&tmp, token.as_bytes())?;

    let published = fs::hard_link(&tmp, path);
    let _ = fs::remove_file(&tmp);
    match published {
        Ok(()) => Ok(token),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => read_token_settled(path).ok_or_else(|| {
            format!("{} exists but does not hold a valid token", path.display())
        }),
        // No hard-link support on this volume: create the final file directly.
        Err(_) => match write_private_file(path, token.as_bytes()) {
            Ok(()) => Ok(token),
            Err(err) => read_token_settled(path).ok_or(err),
        },
    }
}

/// Elevated variant of the create path: the state folder is user-writable, so never delete,
/// hard-link or rename there. A malformed file is rewritten in place through a verified handle;
/// a missing one is created directly (`CREATE_NEW`, final link not followed, handle verified).
fn create_guarded(path: &Path) -> Result<String, String> {
    if let Some(parent) = path.parent() {
        fs_guard::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }
    let token = generate_token()?;
    if fs::symlink_metadata(path).is_ok() {
        fs_guard::write_in_place(path, token.as_bytes())
            .map_err(|e| format!("failed to replace malformed {}: {e}", path.display()))?;
        return Ok(token);
    }
    fs_guard::check_no_reparse(path).map_err(|e| e.to_string())?;
    match write_private_file(path, token.as_bytes()) {
        Ok(()) => Ok(token),
        Err(err) => read_token_settled(path).ok_or(err),
    }
}

/// Read the token, giving a concurrent writer a moment to finish before judging the file.
fn read_token_settled(path: &Path) -> Option<String> {
    for attempt in 0..4 {
        if let Some(token) = read_token(path) {
            return Some(token);
        }
        if !path.exists() {
            return None;
        }
        if attempt < 3 {
            thread::sleep(Duration::from_millis(25));
        }
    }
    None
}

/// 256 bits from the system CSPRNG, hex-encoded (64 characters). Also what
/// `spacewin --new-token` prints for `agent_remote_token`.
pub fn generate_token() -> Result<String, String> {
    let mut bytes = [0u8; TOKEN_BYTES];
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            bytes.as_mut_ptr(),
            bytes.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status != 0 {
        return Err(format!("BCryptGenRandom failed (NTSTATUS {status:#x})"));
    }
    let mut out = String::with_capacity(TOKEN_BYTES * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    Ok(out)
}

/// String SID of the user this process runs as (e.g. `S-1-5-21-...`).
fn current_user_sid_string() -> Option<String> {
    crate::win32::identity::current_user_sid()
}

/// Security descriptors to try, strictest first. The last resort (`None`) inherits the parent
/// directory's ACL, which inside the user profile is still limited to the user, SYSTEM and
/// Administrators.
fn private_file_sddl_candidates() -> Vec<Option<String>> {
    let mut out = Vec::new();
    if let Some(sid) = current_user_sid_string() {
        let dacl = format!("D:P(A;;FA;;;{sid})(A;;FA;;;SY)(A;;FA;;;BA)");
        // Medium label, no-write-up + no-read-up + no-execute-up: Low-IL processes cannot read.
        out.push(Some(format!("{dacl}S:(ML;;NWNRNX;;;ME)")));
        out.push(Some(dacl));
    }
    out.push(None);
    out
}

/// Create `path` (which must not exist yet) readable only by the current user and write `bytes`.
fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    let path_w: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let mut last_err = String::from("no security descriptor candidates");
    for sddl in private_file_sddl_candidates() {
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        if let Some(text) = &sddl {
            let sddl_w: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
            let converted = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl_w.as_ptr(),
                    SDDL_REVISION_1,
                    &mut sd,
                    std::ptr::null_mut(),
                ) != 0
            };
            if !converted {
                last_err = format!(
                    "security descriptor rejected: {}",
                    std::io::Error::last_os_error()
                );
                continue;
            }
        }
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        let sa_ptr = if sd.is_null() {
            std::ptr::null()
        } else {
            &sa as *const SECURITY_ATTRIBUTES
        };
        let handle = unsafe {
            CreateFileW(
                path_w.as_ptr(),
                GENERIC_WRITE,
                0,
                sa_ptr,
                CREATE_NEW,
                // A link planted at the name makes CREATE_NEW fail instead of being followed.
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                std::ptr::null_mut(),
            )
        };
        let create_err = std::io::Error::last_os_error();
        if !sd.is_null() {
            unsafe {
                LocalFree(sd);
            }
        }
        if handle == INVALID_HANDLE_VALUE {
            last_err = format!("failed to create {}: {create_err}", path.display());
            if create_err.kind() == ErrorKind::AlreadyExists {
                break;
            }
            continue;
        }
        let mut file = unsafe { File::from_raw_handle(handle.cast()) };
        let elevated = fs_guard::active();
        if elevated {
            // A parent folder swapped for a junction after the check shows up here.
            fs_guard::verify_opened(&file, path)
                .map_err(|e| format!("failed to create {}: {e}", path.display()))?;
        }
        return file
            .write_all(bytes)
            .and_then(|()| file.sync_all())
            .map_err(|e| {
                if !elevated {
                    let _ = fs::remove_file(path);
                }
                format!("failed to write {}: {e}", path.display())
            });
    }
    Err(last_err)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "spacewin-token-test-{tag}-{}-{:?}",
            std::process::id(),
            thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn token_is_generated_once_and_reused() {
        let dir = scratch_dir("reuse");
        let path = dir.join("nested").join(TOKEN_FILE_NAME);
        assert!(read_token(&path).is_none());

        let first = load_or_create(&path).expect("create token");
        assert_eq!(first.len(), TOKEN_BYTES * 2);
        assert!(first.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(read_token(&path).as_deref(), Some(first.as_str()));
        assert_eq!(load_or_create(&path).expect("reuse token"), first);

        // No temporary file is left behind next to the token.
        let leftovers: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name())
            .filter(|n| n.to_string_lossy() != TOKEN_FILE_NAME)
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");

        // Two generated tokens never collide.
        assert_ne!(generate_token().unwrap(), generate_token().unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn malformed_token_file_is_never_used_and_gets_replaced() {
        let dir = scratch_dir("malformed");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(TOKEN_FILE_NAME);

        for bad in ["", "short", "has spaces in the middle of the token value!!", "line1\nline2-0123456789-0123456789-0123456789"] {
            fs::write(&path, bad).unwrap();
            assert!(read_token(&path).is_none(), "{bad:?}");
        }
        let fresh = load_or_create(&path).expect("replace malformed token");
        assert_eq!(fresh.len(), TOKEN_BYTES * 2);
        assert_eq!(read_token(&path).as_deref(), Some(fresh.as_str()));

        // Surrounding whitespace (an editor's trailing newline) is tolerated.
        fs::write(&path, format!("  {fresh}\r\n")).unwrap();
        assert_eq!(read_token(&path).as_deref(), Some(fresh.as_str()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_first_runs_agree_on_one_token() {
        let dir = scratch_dir("race");
        let path = dir.join(TOKEN_FILE_NAME);
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let p = path.clone();
                thread::spawn(move || load_or_create(&p))
            })
            .collect();
        let tokens: Vec<String> = handles
            .into_iter()
            .map(|h| h.join().unwrap().expect("token"))
            .collect();
        assert!(tokens.iter().all(|t| t == &tokens[0]), "{tokens:?}");
        assert_eq!(read_token(&path).as_deref(), Some(tokens[0].as_str()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn token_file_gets_a_private_security_descriptor() {
        let sid = current_user_sid_string().expect("current user SID");
        assert!(sid.starts_with("S-1-"), "{sid}");
        let candidates = private_file_sddl_candidates();
        assert_eq!(candidates.len(), 3);
        let strict = candidates[0].as_deref().unwrap();
        assert!(strict.starts_with("D:P(A;;FA;;;S-1-"));
        assert!(strict.ends_with("S:(ML;;NWNRNX;;;ME)"));
        assert!(!strict.contains(";WD)") && !strict.contains(";AU)") && !strict.contains(";BU)"));
        assert!(candidates[2].is_none());

        // An existing file is never overwritten by the private-file writer.
        let dir = scratch_dir("sd");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(TOKEN_FILE_NAME);
        write_private_file(&path, b"first").expect("create private file");
        assert!(write_private_file(&path, b"second").is_err());
        assert_eq!(fs::read(&path).unwrap(), b"first");
        let _ = fs::remove_dir_all(&dir);
    }
}
