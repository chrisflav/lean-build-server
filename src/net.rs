//! One stream type for both deployments: a Unix socket when the server runs on the same machine
//! as the pods, TCP when it runs elsewhere.

use anyhow::{Context, Result};
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::Duration;

pub enum Stream {
    Unix(UnixStream),
    Tcp(TcpStream),
}

/// How long either side may be silent. Both send a ping every `PING`.
pub const SILENCE: Duration = Duration::from_secs(60);
pub const PING: Duration = Duration::from_secs(10);

impl Stream {
    /// `unix:/path` or `host:port`.
    pub fn connect(address: &str) -> io::Result<Stream> {
        let stream = match address.strip_prefix("unix:") {
            Some(path) => Stream::Unix(UnixStream::connect(path)?),
            None => Stream::Tcp(TcpStream::connect(address)?),
        };
        stream.prepare()?;
        Ok(stream)
    }

    fn prepare(&self) -> io::Result<()> {
        match self {
            Stream::Unix(s) => {
                s.set_read_timeout(Some(SILENCE))?;
                s.set_write_timeout(Some(SILENCE))
            }
            Stream::Tcp(s) => {
                s.set_nodelay(true)?;
                s.set_read_timeout(Some(SILENCE))?;
                s.set_write_timeout(Some(SILENCE))
            }
        }
    }

    fn fd(&self) -> RawFd {
        match self {
            Stream::Unix(s) => s.as_raw_fd(),
            Stream::Tcp(s) => s.as_raw_fd(),
        }
    }

    /// Lets writes take as long as the other side likes.
    pub fn wait_for_reader(&self) -> io::Result<()> {
        match self {
            Stream::Unix(s) => s.set_write_timeout(None),
            Stream::Tcp(s) => s.set_write_timeout(None),
        }
    }

    /// Whether the other side is gone, even if there is something left to read.
    pub fn hung_up(&self) -> bool {
        hung_up(self.fd())
    }

    pub fn try_clone(&self) -> io::Result<Stream> {
        Ok(match self {
            Stream::Unix(s) => Stream::Unix(s.try_clone()?),
            Stream::Tcp(s) => Stream::Tcp(s.try_clone()?),
        })
    }

    pub fn shutdown(&self) {
        let _ = match self {
            Stream::Unix(s) => s.shutdown(Shutdown::Both),
            Stream::Tcp(s) => s.shutdown(Shutdown::Both),
        };
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Unix(s) => s.read(buf),
            Stream::Tcp(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Unix(s) => s.write(buf),
            Stream::Tcp(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub fn hung_up(fd: RawFd) -> bool {
    let mut p = libc::pollfd { fd, events: libc::POLLRDHUP, revents: 0 };
    unsafe { libc::poll(&mut p, 1, 0) > 0 && p.revents & (libc::POLLRDHUP | libc::POLLHUP | libc::POLLERR) != 0 }
}

pub enum Listener {
    Unix(UnixListener),
    Tcp(TcpListener),
}

impl Listener {
    pub fn bind(address: &str) -> Result<Listener> {
        let what = || format!("cannot listen on {address}");
        if let Some(path) = address.strip_prefix("unix:") {
            // A socket left by an earlier run; a live server would still answer on it.
            if UnixStream::connect(path).is_ok() {
                anyhow::bail!("another server is listening on {address}");
            }
            let _ = std::fs::remove_file(path);
            let listener = UnixListener::bind(path).with_context(what)?;
            // Pods run as other users; the token is what admits a client.
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666))?;
            Ok(Listener::Unix(listener))
        } else {
            Ok(Listener::Tcp(TcpListener::bind(address).with_context(what)?))
        }
    }

    pub fn accept(&self) -> io::Result<Stream> {
        let stream = match self {
            Listener::Unix(l) => Stream::Unix(l.accept()?.0),
            Listener::Tcp(l) => Stream::Tcp(l.accept()?.0),
        };
        stream.prepare()?;
        Ok(stream)
    }
}
