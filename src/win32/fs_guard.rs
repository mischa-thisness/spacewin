//! File access rules for a process that may hold an elevated (administrator) token.
//!
//! SpaceWin's config, session, log and token files live in the user's profile, which every
//! process running as that user can modify. If the daemon runs elevated (the opt-in
//! `install-task.ps1 -Elevated` mode), a junction or symbolic link planted in those folders would
//! turn its writes, renames and deletes into privileged operations on arbitrary files. While the
//! process is elevated, therefore:
//! - path overrides from the environment (`SPACEWIN_CONFIG`, `SPACEWIN_MCP_TOKEN_FILE`,
//!   `USERPROFILE`) are ignored by the callers and the profile folder comes from the token;
//! - paths must be absolute, no existing component may be a reparse point, files are opened
//!   without following a final reparse point, and the opened handle must resolve to exactly the
//!   requested path (which catches a junction swapped in after the component check);
//! - files are rewritten in place through that handle instead of via temporary files, renames
//!   or deletes, which act on paths and cannot be checked the same way.
//!
//! Unelevated, everything here falls through to plain `std::fs`: the user can already do
//! anything the process could.

use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf};

use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_NAME_NORMALIZED, GetFileInformationByHandle, GetFinalPathNameByHandleW,
};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

/// Whether the guarded rules apply (this process is elevated).
#[must_use]
pub fn active() -> bool {
    crate::win32::identity::current_process_is_elevated()
}

fn refused(path: &Path, why: &str) -> io::Error {
    io::Error::new(
        ErrorKind::PermissionDenied,
        format!("refusing {} while elevated: {why}", path.display()),
    )
}

/// Fail unless `path` is absolute, has no `..`, and no existing component of it is a reparse
/// point (junction, symbolic link, mount point). Components that do not exist yet are fine.
pub fn check_no_reparse(path: &Path) -> io::Result<()> {
    if !path.is_absolute() {
        return Err(refused(path, "path is not absolute"));
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(refused(path, "path contains '..'"));
    }
    let mut cur = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(_) | Component::RootDir => {
                cur.push(comp);
                continue;
            }
            Component::CurDir | Component::ParentDir => continue,
            Component::Normal(_) => cur.push(comp),
        }
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    return Err(refused(
                        path,
                        &format!("{} is a junction or symbolic link", cur.display()),
                    ));
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Lowercased, backslash-separated form of a path for comparison, without the `\\?\` prefix
/// that `GetFinalPathNameByHandleW` adds.
fn normalize_for_compare(raw: &str) -> String {
    let mut s = raw.replace('/', "\\");
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        s = format!(r"\\{rest}");
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        s = rest.to_owned();
    }
    let trimmed = s.trim_end_matches('\\');
    trimmed.to_lowercase()
}

fn final_path_of(file: &File) -> io::Result<String> {
    let handle = file.as_raw_handle().cast();
    let mut buf = vec![0u16; 512];
    loop {
        let n = unsafe {
            GetFinalPathNameByHandleW(
                handle,
                buf.as_mut_ptr(),
                buf.len() as u32,
                FILE_NAME_NORMALIZED,
            )
        } as usize;
        if n == 0 {
            return Err(io::Error::last_os_error());
        }
        if n < buf.len() {
            return Ok(String::from_utf16_lossy(&buf[..n]));
        }
        // Too small: `n` is the required size including the terminator.
        buf.resize(n + 1, 0);
    }
}

/// Check an opened handle: not a reparse point, and it resolves to exactly `path`.
pub fn verify_opened(file: &File, path: &Path) -> io::Result<()> {
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(file.as_raw_handle().cast(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(refused(path, "it is a junction or symbolic link"));
    }
    let actual = final_path_of(file)?;
    if normalize_for_compare(&actual) != normalize_for_compare(&path.to_string_lossy()) {
        return Err(refused(path, &format!("it resolves to {actual}")));
    }
    Ok(())
}

/// Open `path` with the guarded rules regardless of elevation. Do not pass `truncate(true)`:
/// the file is verified only after it is opened, so truncate through the returned handle.
///
/// A file with more than one name is refused for reads as well as writes: a hard link planted
/// in a user-writable folder resolves to the requested path, so only the link count reveals
/// that the handle reaches a file elsewhere. Writing would modify that file (for example a
/// system file the user cannot write); reading would let its contents surface in parse errors
/// that end up in the user-readable log or an agent reply.
pub fn open_guarded(path: &Path, opts: &OpenOptions) -> io::Result<File> {
    check_no_reparse(path)?;
    let mut opts = opts.clone();
    opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    let file = opts.open(path)?;
    verify_opened(&file, path)?;
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(file.as_raw_handle().cast(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if info.nNumberOfLinks > 1 {
        return Err(refused(path, "it has other hard links"));
    }
    Ok(file)
}

/// Open `path` for writing (created when missing) with the guarded rules.
pub fn open_for_rewrite(path: &Path) -> io::Result<File> {
    open_guarded(path, OpenOptions::new().write(true).create(true))
}

/// Open `path`: guarded while elevated, plain `OpenOptions::open` otherwise.
pub fn open(path: &Path, opts: &OpenOptions) -> io::Result<File> {
    if active() {
        open_guarded(path, opts)
    } else {
        opts.open(path)
    }
}

/// `fs::read_to_string`, guarded while elevated.
pub fn read_to_string(path: &Path) -> io::Result<String> {
    let mut out = String::new();
    open(path, OpenOptions::new().read(true))?.read_to_string(&mut out)?;
    Ok(out)
}

/// `fs::create_dir_all`, refusing (while elevated) to create anything below a reparse point.
pub fn create_dir_all(dir: &Path) -> io::Result<()> {
    if !active() {
        return fs::create_dir_all(dir);
    }
    create_dir_all_guarded(dir)
}

fn create_dir_all_guarded(dir: &Path) -> io::Result<()> {
    check_no_reparse(dir)?;
    fs::create_dir_all(dir)?;
    check_no_reparse(dir)
}

/// Replace the contents of `path` through one verified handle: no temporary file, rename or
/// delete. Creates the file and its parent folders when missing. Not atomic; used only while
/// elevated, where the path-based atomic replace is unsafe.
pub fn write_in_place(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        create_dir_all_guarded(parent)?;
    }
    let mut file = open_for_rewrite(path)?;
    file.set_len(0)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// `%SystemRoot%\System32`, from the API rather than the environment.
#[must_use]
pub fn system_dir() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    let mut buf = vec![0u16; 260];
    let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n == 0 || n >= buf.len() {
        return None;
    }
    Some(std::ffi::OsString::from_wide(&buf[..n]).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch folder spelled the way `GetFinalPathNameByHandleW` reports it (long names).
    fn scratch_dir(tag: &str) -> PathBuf {
        let base = fs::canonicalize(std::env::temp_dir()).expect("canonical temp dir");
        let base = PathBuf::from(normalize_display(&base));
        let dir = base.join(format!("spacewin-fsguard-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn normalize_display(p: &Path) -> String {
        let s = p.to_string_lossy();
        s.strip_prefix(r"\\?\").unwrap_or(&s).to_owned()
    }

    #[test]
    fn compare_form_strips_prefix_and_case() {
        assert_eq!(
            normalize_for_compare(r"\\?\C:\Profiles\Someone\.config\spacewin\config.toml"),
            normalize_for_compare(r"c:/profiles/someone/.config/spacewin/config.toml")
        );
        assert_eq!(
            normalize_for_compare(r"\\?\UNC\server\share\x"),
            r"\\server\share\x"
        );
        assert_ne!(
            normalize_for_compare(r"\\?\C:\Windows\System32\x.dll"),
            normalize_for_compare(r"C:\Profiles\Someone\.local\state\spacewin\session.json")
        );
    }

    #[test]
    fn relative_and_parent_paths_are_refused() {
        assert!(check_no_reparse(Path::new(r"relative\file.txt")).is_err());
        assert!(check_no_reparse(Path::new(r"C:\a\..\b.txt")).is_err());
    }

    #[test]
    fn guarded_write_roundtrips_and_rewrites_in_place() {
        let dir = scratch_dir("rw");
        let path = dir.join("nested").join("state.json");
        write_in_place(&path, b"first version, longer").expect("create");
        write_in_place(&path, b"second").expect("rewrite");
        let mut out = String::new();
        open_guarded(&path, OpenOptions::new().read(true))
            .expect("open guarded")
            .read_to_string(&mut out)
            .unwrap();
        assert_eq!(out, "second");
        // Nothing but the file itself was created: no temporary or backup files.
        let names: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name())
            .collect();
        assert_eq!(names.len(), 1, "{names:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn junction_in_the_path_is_refused() {
        let dir = scratch_dir("junction");
        let target = dir.join("elsewhere");
        let link = dir.join("state");
        fs::create_dir_all(&target).unwrap();
        // Junctions need no privilege; skip quietly where mklink is unavailable.
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&target)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !made {
            eprintln!("skipped: mklink /J unavailable");
            let _ = fs::remove_dir_all(&dir);
            return;
        }
        let through_link = link.join("session.json");
        let err = write_in_place(&through_link, b"x").expect_err("junction must be refused");
        assert_eq!(err.kind(), ErrorKind::PermissionDenied, "{err}");
        assert!(!target.join("session.json").exists());
        assert!(open_guarded(&through_link, OpenOptions::new().read(true)).is_err());
        assert!(create_dir_all_guarded(&link.join("sub")).is_err());
        // A handle obtained through the junction (as after a swap that races the component
        // check) fails the post-open verification.
        fs::write(target.join("planted.txt"), b"x").unwrap();
        let raced = File::open(link.join("planted.txt")).expect("open through junction");
        assert!(verify_opened(&raced, &link.join("planted.txt")).is_err());
        drop(raced);
        let direct = File::open(target.join("planted.txt")).unwrap();
        verify_opened(&direct, &target.join("planted.txt")).expect("direct handle verifies");
        drop(direct);
        assert!(!target.join("sub").exists());
        let _ = fs::remove_dir(&link);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hard_linked_file_is_not_rewritten() {
        let dir = scratch_dir("hardlink");
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("elsewhere.txt");
        fs::write(&target, b"keep").unwrap();
        let link = dir.join("session.json");
        if fs::hard_link(&target, &link).is_err() {
            eprintln!("skipped: hard links unavailable on this volume");
            let _ = fs::remove_dir_all(&dir);
            return;
        }
        let err = write_in_place(&link, b"x").expect_err("hard link must be refused");
        assert_eq!(err.kind(), ErrorKind::PermissionDenied, "{err}");
        assert!(open_for_rewrite(&link).is_err());
        // Reads are refused too, so the linked file's contents never reach a parse error.
        let err = open_guarded(&link, OpenOptions::new().read(true))
            .expect_err("hard-linked read must be refused");
        assert_eq!(err.kind(), ErrorKind::PermissionDenied, "{err}");
        assert_eq!(fs::read(&target).unwrap(), b"keep");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn system_dir_is_absolute() {
        let sys = system_dir().expect("system dir");
        assert!(sys.is_absolute());
        assert!(sys.join("notepad.exe").exists());
    }
}
