//! The server's configuration file.

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Where to listen: `unix:/path` for pods on this machine, `address:port` for others. The
    /// protocol is not encrypted, so an address other than loopback belongs on a private network.
    pub listen: Vec<String>,
    /// Holds the token every client has to present. Optional if only Unix sockets are used.
    #[serde(default)]
    pub token_file: Option<PathBuf>,
    /// Everything the server keeps. One file system, so that results can be hard links.
    pub data_dir: PathBuf,
    /// How many `lean` processes may run at once.
    pub cores: usize,
    /// How much memory they may use together.
    pub memory_mb: u64,
    /// How much one of them may use while no other runs. Some files need more than fits next to
    /// others. By default no more than `memory_mb`.
    #[serde(default)]
    pub alone_memory_mb: u64,
    /// What `lean` may be expected to need the first time a module is compiled.
    #[serde(default = "default_job_memory")]
    pub default_job_memory_mb: u64,
    /// Directories holding toolchains under elan's names, searched before downloading one.
    #[serde(default)]
    pub toolchain_dirs: Vec<PathBuf>,
    /// The toolchain for a `lean` outside any project.
    #[serde(default)]
    pub default_toolchain: Option<String>,
    /// Arguments for bubblewrap that provide a system: glibc, a shell, git, curl, certificates.
    #[serde(default = "default_system")]
    pub system: Vec<String>,
    /// Whether `lake update` may reach the network. It runs the project's own code there.
    #[serde(default)]
    pub network_for_update: bool,
    /// Whether results found with a saved elaboration state are shared with other workspaces. They
    /// can differ from those of a whole run if commands communicate through references in memory.
    #[serde(default)]
    pub share_incremental: bool,
    /// How dependencies may be fetched. With `https:ssh`, also with the server's SSH keys, and what
    /// they give access to is then available to every pod.
    #[serde(default = "default_protocols")]
    pub git_protocols: String,
    #[serde(default = "default_results")]
    pub results_gb: u64,
    #[serde(default = "default_snapshots")]
    pub snapshots_gb: u64,
    /// Workspaces, sources and dependencies unused for this long are deleted.
    #[serde(default = "default_days")]
    pub keep_days: u64,
}

fn default_protocols() -> String {
    "https".into()
}
fn default_job_memory() -> u64 {
    1500
}
fn default_results() -> u64 {
    100
}
fn default_snapshots() -> u64 {
    20
}
fn default_days() -> u64 {
    14
}

fn default_system() -> Vec<String> {
    let mut args: Vec<String> = vec![];
    let mut add = |parts: &[&str]| args.extend(parts.iter().map(|p| p.to_string()));
    add(&["--ro-bind", "/usr", "/usr", "--ro-bind", "/etc", "/etc"]);
    for name in ["bin", "lib", "lib64", "sbin"] {
        if let Ok(target) = std::fs::read_link(Path::new("/").join(name)) {
            add(&["--symlink", target.to_str().unwrap_or("usr"), &format!("/{name}")]);
        } else if Path::new("/").join(name).is_dir() {
            add(&["--ro-bind", &format!("/{name}"), &format!("/{name}")]);
        }
    }
    args
}

impl Config {
    pub fn load(path: &str) -> Result<(Config, Option<String>)> {
        let text = std::fs::read_to_string(path).with_context(|| path.to_string())?;
        let config: Config = toml::from_str(&text).with_context(|| path.to_string())?;
        if config.cores == 0 || config.listen.is_empty() {
            bail!("{path}: `cores` and `listen` must not be empty");
        }
        let token = match &config.token_file {
            Some(file) => {
                let token = std::fs::read_to_string(file).with_context(|| file.display().to_string())?;
                Some(token.trim().to_string()).filter(|t| !t.is_empty())
            }
            None => None,
        };
        if token.is_none() && config.listen.iter().any(|l| !l.starts_with("unix:")) {
            bail!("{path}: listening on TCP needs a non-empty `token_file`");
        }
        Ok((config, token))
    }
}
