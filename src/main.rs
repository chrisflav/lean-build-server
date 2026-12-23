//! A build server for Lean. One program plays three parts, by the name it is called as:
//!
//! * `lean-build-server serve CONFIG` is the server;
//! * `lake` and `lean` are the clients in the pods;
//! * `lean` inside the server's sandbox is what Lake calls instead of the compiler.

mod client;
mod compile;
mod config;
mod deps;
mod net;
mod objects;
mod safefs;
mod sandbox;
mod sched;
mod server;
mod shim;
mod wire;
mod workspace;

use std::io::Write;
use std::path::Path;

const USAGE: &str = "usage:
  lean-build-server serve CONFIG    run the server
  lean-build-server status          show what the server is doing
  lake ..., lean ...                run Lake or Lean on the server (links to this program)

The client reads /etc/lean-build-server/client.toml (or $LBS_CONFIG), and the variables
LBS_ADDRESS (unix:/path or host:port), LBS_TOKEN or LBS_TOKEN_FILE, LBS_WAIT_SECONDS (how
long to wait for a server that is down) and LBS_SOURCES=0 (do not fetch the sources of
dependencies). Only variables named LEAN_* and LAKE_* reach the command, and those listed in
LBS_ENV, separated by commas.";

fn main() {
    let mut args = std::env::args();
    let name = args.next().unwrap_or_default();
    let name = Path::new(&name).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let args: Vec<String> = args.collect();
    let inside = Path::new(sandbox::SOCKET).exists();
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match (name.as_str(), &words[..]) {
        ("lean" | "leanir", _) if inside => shim::run(&name, args),
        ("lake" | "lean", _) => client::run(&name, args),
        (_, ["serve", config]) => server::serve(config).map(|_| 0),
        (_, ["status"]) => client::status(),
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    };
    let code = result.unwrap_or_else(|e| {
        let _ = writeln!(std::io::stderr(), "lean-build-server: {e:#}");
        client::TROUBLE
    });
    std::process::exit(code);
}
