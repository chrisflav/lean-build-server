//! File access inside a workspace that never follows a symbolic link out of it.
//!
//! Commands run sandboxed, but the server reads and writes their files from outside. A link such
//! as `src -> /etc` planted by a command must not turn that into access to the server's files.

use anyhow::{bail, Result};
use std::ffi::CString;
use std::fs::File;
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
        // An (empty) directory in the way.
        unsafe { libc::unlinkat(dir.as_raw_fd(), to.as_ptr(), libc::AT_REMOVEDIR) };
        if go().is_err() {
            unsafe { libc::unlinkat(dir.as_raw_fd(), from.as_ptr(), 0) };
            return Err(e.into());
        }
    }
    Ok(())
}

pub fn write(root: &Path, rel: &str, data: &[u8], exec: bool) -> Result<()> {
    let (dir, name) = parent(root, rel, true)?;
    let tmp = temporary();
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let mode = if exec { 0o755 } else { 0o644 };
    let fd = check(unsafe { libc::openat(dir.as_raw_fd(), c(&tmp)?.as_ptr(), flags, mode) })?;
    unsafe { File::from_raw_fd(fd) }.write_all(data)?;
    rename(&dir, &tmp, name)
}

pub fn link(root: &Path, rel: &str, target: &str) -> Result<()> {
    let (dir, name) = parent(root, rel, true)?;
    let tmp = temporary();
    check(unsafe { libc::symlinkat(c(target)?.as_ptr(), dir.as_raw_fd(), c(&tmp)?.as_ptr()) })?;
    rename(&dir, &tmp, name)
}

/// Puts `source` at `rel` as a hard link, or as a copy where that is impossible.
pub fn hard_link(root: &Path, rel: &str, source: &Path) -> Result<()> {
    let (dir, name) = parent(root, rel, true)?;
    let tmp = temporary();
    let from = CString::new(source.as_os_str().as_bytes())?;
    let to = c(&tmp)?;
    let linked = unsafe { libc::linkat(libc::AT_FDCWD, from.as_ptr(), dir.as_raw_fd(), to.as_ptr(), 0) };
    if linked < 0 {
        drop(dir);
        return write(root, rel, &std::fs::read(source)?, false);
    }
    rename(&dir, &tmp, name)
}

pub fn remove(root: &Path, rel: &str) -> Result<()> {
    let (dir, name) = match parent(root, rel, false) {
        Ok(found) => found,
        Err(_) => return Ok(()),
    };
    unsafe { libc::unlinkat(dir.as_raw_fd(), c(name)?.as_ptr(), 0) };
    Ok(())
}
