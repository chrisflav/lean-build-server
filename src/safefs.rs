//! File access inside a workspace that never follows a symbolic link out of it.
//!
//! Commands run sandboxed, but the server reads and writes their files from outside. A link such
//! as `src -> /etc` planted by a command must not turn that into access to the server's files.

use crate::objects::Objects;
use anyhow::{bail, Result};
use std::ffi::CString;
use std::fs::{File, Metadata};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

fn c(s: &str) -> Result<CString> {
    Ok(CString::new(s)?)
}

fn check(ret: libc::c_int) -> io::Result<libc::c_int> {
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

fn open_dir(path: &Path) -> Result<OwnedFd> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    let fd = unsafe { libc::open(path.as_ptr(), libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC) };
    Ok(unsafe { OwnedFd::from_raw_fd(check(fd)?) })
}

/// Opens the directory holding `rel`, optionally creating it. A link or file in the way is
/// replaced if `create`, and an error otherwise.
fn parent<'a>(root: &Path, rel: &'a str, create: bool) -> Result<(OwnedFd, &'a str)> {
    let mut parts = crate::wire::relative_parts(rel)?;
    let name = parts.pop().unwrap();
    let mut dir = open_dir(root)?;
    let flags = libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    for part in parts {
        let p = c(part)?;
        let mut fd = unsafe { libc::openat(dir.as_raw_fd(), p.as_ptr(), flags) };
        if fd < 0 && create {
            unsafe {
                libc::unlinkat(dir.as_raw_fd(), p.as_ptr(), 0);
                libc::mkdirat(dir.as_raw_fd(), p.as_ptr(), 0o755);
                fd = libc::openat(dir.as_raw_fd(), p.as_ptr(), flags);
            }
        }
        dir = unsafe { OwnedFd::from_raw_fd(check(fd)?) };
    }
    Ok((dir, name))
}

pub fn read(root: &Path, rel: &str) -> Result<Vec<u8>> {
    let (dir, name) = parent(root, rel, false)?;
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
    let fd = check(unsafe { libc::openat(dir.as_raw_fd(), c(name)?.as_ptr(), flags) })?;
    let mut file = unsafe { File::from_raw_fd(fd) };
    if !file.metadata()?.is_file() {
        bail!("{rel} is not a regular file");
    }
    let mut data = vec![];
    file.read_to_end(&mut data)?;
    Ok(data)
}

fn temporary() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(".lbs-tmp-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))
}

fn rename(dir: &OwnedFd, tmp: &str, name: &str) -> Result<()> {
    let (from, to) = (c(tmp)?, c(name)?);
    let go = || check(unsafe { libc::renameat(dir.as_raw_fd(), from.as_ptr(), dir.as_raw_fd(), to.as_ptr()) });
    if let Err(e) = go() {
        // Directories in the way go if no file is left in them but links to build files, of which
        // the pod knows nothing.
        remove_empty(dir, name);
        if go().is_err() {
            unsafe { libc::unlinkat(dir.as_raw_fd(), from.as_ptr(), 0) };
            return Err(e.into());
        }
    }
    Ok(())
}

fn remove_empty(parent: &OwnedFd, name: &str) {
    let Ok(name) = c(name) else { return };
    let flags = libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let Ok(fd) = check(unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) }) else { return };
    let dir = unsafe { OwnedFd::from_raw_fd(fd) };
    let path = format!("/proc/self/fd/{}", dir.as_raw_fd());
    for item in std::fs::read_dir(path).into_iter().flatten().flatten() {
        let Ok(name) = item.file_name().into_string() else { continue };
        if item.file_type().is_ok_and(|t| t.is_dir()) {
            remove_empty(&dir, &name);
        } else if std::fs::read_link(item.path()).is_ok_and(|t| Objects::linked(&t).is_some()) {
            let _ = c(&name).map(|name| unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) });
        }
    }
    unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) };
}

/// Opens a directory below `root`, replacing links and files in the way. What is done by way of
/// `/proc/<pid>/fd` then happens in this directory and nowhere else.
pub fn directory(root: &Path, rel: &str) -> Result<OwnedFd> {
    Ok(parent(root, &format!("{rel}/x"), true)?.0)
}

/// Whether this is a directory, and not by way of a link.
pub fn is_directory(root: &Path, rel: &str) -> bool {
    parent(root, &format!("{rel}/x"), false).is_ok()
}

/// Removes a directory if it is empty.
pub fn remove_directory(root: &Path, rel: &str) -> bool {
    let Ok((dir, name)) = parent(root, rel, false) else { return false };
    c(name).is_ok_and(|name| unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) == 0 })
}

/// Lists a directory even if a command took away the permission to.
pub fn entries(dir: &Path) -> io::Result<Vec<std::fs::DirEntry>> {
    use std::os::unix::fs::PermissionsExt;
    let list = || Ok(std::fs::read_dir(dir)?.flatten().collect());
    match std::fs::symlink_metadata(dir) {
        Ok(m) if m.is_dir() && m.permissions().mode() & 0o700 != 0o700 => {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755))?;
            list()
        }
        _ => list(),
    }
}

/// Replaces a file. Gives what is known of the new one before anybody else could change it.
pub fn write(root: &Path, rel: &str, data: &[u8], exec: bool) -> Result<Metadata> {
    let (dir, name) = parent(root, rel, true)?;
    let tmp = temporary();
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let mode = if exec { 0o755 } else { 0o644 };
    let fd = check(unsafe { libc::openat(dir.as_raw_fd(), c(&tmp)?.as_ptr(), flags, mode) })?;
    let mut file = unsafe { File::from_raw_fd(fd) };
    file.write_all(data)?;
    let meta = file.metadata()?;
    rename(&dir, &tmp, name)?;
    Ok(meta)
}

pub fn link(root: &Path, rel: &str, target: &str) -> Result<()> {
    let (dir, name) = parent(root, rel, true)?;
    let tmp = temporary();
    check(unsafe { libc::symlinkat(c(target)?.as_ptr(), dir.as_raw_fd(), c(&tmp)?.as_ptr()) })?;
    rename(&dir, &tmp, name)
}

/// The names in a directory. Empty if it does not exist.
pub fn list(root: &Path, rel: &str) -> Vec<String> {
    let Ok((dir, _)) = parent(root, &format!("{rel}/x"), false) else { return vec![] };
    let names = std::fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd())).into_iter().flatten().flatten();
    names.filter_map(|e| e.file_name().into_string().ok()).collect()
}

/// Removes a file or an empty directory, if there is one.
pub fn remove(root: &Path, rel: &str) -> Result<()> {
    let (dir, name) = match parent(root, rel, false) {
        Ok(found) => found,
        Err(_) => return Ok(()),
    };
    let name = c(name)?;
    unsafe {
        if libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) < 0 {
            libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR);
        }
    }
    Ok(())
}
