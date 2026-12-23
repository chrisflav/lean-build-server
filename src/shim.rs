//! What Lake finds as `lean` on the server: it hands the call over and relays the answer.

use crate::sandbox::{LIBRARIES, REAL, SOCKET, TOOLCHAIN};
use crate::wire::{self, ExecReply, Kind, ToolCall};
use anyhow::{bail, Context, Result};
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::Command;

pub fn run(tool: &str, args: Vec<String>) -> Result<i32> {
    let real = |args: &[String]| Command::new(format!("{TOOLCHAIN}/bin/{tool}{REAL}")).args(args).exec();
    let libraries = std::env::var("LD_LIBRARY_PATH").unwrap_or_default();
    if !libraries.starts_with(LIBRARIES) {
        std::env::set_var("LD_LIBRARY_PATH", format!("{LIBRARIES}:{libraries}").trim_end_matches(':'));
    }
    // Lake asks these on every start; they need no scheduling.
    let asks = [
        "--githash",
        "--version",
        "-v",
        "-V",
        "--short-version",
        "--print-prefix",
        "--print-libdir",
        "-h",
        "--help",
        "-g",
        "--features",
    ];
    if args.iter().any(|a| asks.contains(&a.as_str())) || (args.is_empty() && tool == "lean") {
        bail!("{}", real(&args));
    }
    let mut stream = UnixStream::connect(SOCKET).context("the build server's socket")?;
    let env = std::env::vars().filter(|(k, _)| k.starts_with("LEAN_")).collect();
    let cwd = std::env::current_dir()?.to_string_lossy().into_owned();
    wire::send_json(&mut stream, Kind::Hello, &ToolCall { tool: tool.into(), args, cwd, env })?;
    loop {
        let (kind, data) = wire::recv(&mut stream).context("the build server stopped answering")?;
        match kind {
            Kind::Stdout => {
                let mut out = std::io::stdout().lock();
                out.write_all(&data)?;
                out.flush()?;
            }
            Kind::Stderr => std::io::stderr().write_all(&data)?,
            Kind::Exit => return Ok(i32::from_be_bytes(data[..4].try_into()?)),
            Kind::Fail => bail!("{}", String::from_utf8_lossy(&data)),
            Kind::Exec => {
                let reply: ExecReply = wire::from_json(&data)?;
                if let Some(n) = reply.threads {
                    std::env::set_var("LEAN_NUM_THREADS", n.to_string());
                }
                // The place is held for as long as this connection is open, so it has to survive
                // the exec; the standard library opens sockets close-on-exec.
                use std::os::fd::AsRawFd;
                unsafe { libc::fcntl(stream.as_raw_fd(), libc::F_SETFD, 0) };
                bail!("{}", real(&reply.args));
            }
            _ => {}
        }
    }
}
