//! Running tools under bubblewrap, and the mapping between paths inside and outside.

use crate::compile::Scratch;
use crate::config::Config;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

/// Where every toolchain appears inside, so that traces do not depend on the machine.
pub const TOOLCHAIN: &str = "/lean/toolchain";
/// The real tools are next to their stand-ins, with this ending, so that they find the toolchain
/// at its usual path.
pub const REAL: &str = ".real";
/// Saved states name Lean's libraries by the path they were loaded from, so every run has to load
/// them from the same one. This is what `lake env` sets.
pub const LIBRARIES: &str = "/lean/toolchain/lib/lean:/lean/toolchain/lib";
/// The store of build files, which the links in a checkout point to.
pub const OBJECTS: &str = "/lean/objects";
/// Where modules are compiled, wherever the checkout is, so that its place does not matter.
pub const PROJECT: &str = "/lean/project";
/// The socket on which the stand-in reaches the server.
pub const SOCKET: &str = "/lean/server.sock";
/// Where a compile leaves its outputs, and where saved elaboration states are.
pub const OUT: &str = "/lean/out";
pub const STATE: &str = "/lean/state";

/// A workspace as a command sees it.
#[derive(Clone)]
pub struct View {
    /// The project's path inside, which is its path in the pod.
    pub root: String,
    /// The same directory outside.
    pub host: PathBuf,
    pub tmp: PathBuf,
    /// Takes the place of the build directory `.lake`.
    pub lake: Option<PathBuf>,
    pub toolchain: PathBuf,
    pub objects: PathBuf,
    /// Finished dependencies, mounted read-only: name and directory outside.
    pub packages: BTreeMap<String, PathBuf>,
    /// Single files elsewhere that the command named.
    pub extra: BTreeMap<String, PathBuf>,
    /// What stands in for the project's Git repository, mounted read-only.
    pub repository: Option<Arc<Repository>>,
}

pub struct Repository {
    pub dir: Scratch,
    /// Hash of what it was made from.
    pub hash: String,
}

/// A path inside a [`View`], split for the functions of `safefs`.
pub enum Place {
    /// In a directory only the server writes.
    Fixed(PathBuf),
    /// In a directory the commands write: its root, and the path below it.
    Open(PathBuf, String),
}

impl Place {
    pub fn path(&self) -> PathBuf {
        match self {
            Place::Fixed(p) => p.clone(),
            Place::Open(root, rel) => root.join(rel),
        }
    }

    pub fn read(&self) -> anyhow::Result<Vec<u8>> {
        match self {
            Place::Fixed(p) => Ok(std::fs::read(p)?),
            Place::Open(root, rel) => crate::safefs::read(root, rel),
        }
    }
}

impl View {
    pub fn place(&self, inside: &str) -> Option<Place> {
        if inside.split('/').any(|p| p == "..") {
            return None;
        }
        if let Some(rel) = below(inside, &self.root) {
            if let Some((name, rest)) = rel.strip_prefix(".lake/packages/").and_then(|r| r.split_once('/')) {
                if let Some(dir) = self.packages.get(name) {
                    return Some(Place::Fixed(dir.join(rest)));
                }
            }
            return Some(Place::Open(self.host.clone(), rel.to_string()));
        }
        if let Some(path) = self.extra.get(inside) {
            return Some(Place::Fixed(path.clone()));
        }
        if let Some(rel) = below(inside, TOOLCHAIN) {
            return Some(Place::Fixed(self.toolchain.join(rel)));
        }
        below(inside, "/tmp").map(|rel| Place::Open(self.tmp.clone(), rel.to_string()))
    }
}

fn below<'a>(path: &'a str, root: &str) -> Option<&'a str> {
    path.strip_prefix(root)?.strip_prefix('/').filter(|r| !r.is_empty())
}

/// How much of the project a compile may see.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sight {
    /// Everything, writable: the user's own command.
    Command,
    /// Everything, read-only.
    Project,
    /// Everything, writable, but of the build directory only what the compile uses.
    Check,
    /// Only what the compile declares as its inputs; `host` holds nothing else.
    Declared,
}

pub struct Bwrap {
    args: Vec<OsString>,
}

impl Bwrap {
    pub fn new(config: &Config, network: bool) -> Bwrap {
        let mut b = Bwrap { args: vec![] };
        b.add(["--die-with-parent", "--new-session", "--unshare-all"]);
        if network {
            b.add(["--share-net"]);
        }
        b.add(["--dev", "/dev", "--proc", "/proc", "--clearenv"]);
        b.add(config.system.iter());
        if network {
            // Often a link into /run, which is not visible.
            let names = Path::new("/etc/resolv.conf");
            if let Some(real) = std::fs::canonicalize(names).ok().filter(|r| r != names) {
                b.bind(false, &real, &real.to_string_lossy());
            }
        }
        b.add(["--dir", "/home/lean", "--setenv", "HOME", "/home/lean", "--setenv", "LANG", "C.UTF-8"]);
        b.add(["--setenv", "PATH", &format!("{TOOLCHAIN}/bin:/usr/local/bin:/usr/bin:/bin")]);
        b
    }

    pub fn add<S: Into<OsString>>(&mut self, args: impl IntoIterator<Item = S>) -> &mut Self {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub fn bind(&mut self, writable: bool, outside: &Path, inside: &str) -> &mut Self {
        self.args.push(if writable { "--bind" } else { "--ro-bind" }.into());
        self.args.push(outside.into());
        self.args.push(inside.into());
        self
    }

    /// Puts `program` in the place of the tools that compile.
    pub fn stand_in(&mut self, toolchain: &Path, program: &Path) -> std::io::Result<&mut Self> {
        let bin = format!("{TOOLCHAIN}/bin");
        self.add(["--tmpfs", &bin]);
        for tool in std::fs::read_dir(toolchain.join("bin"))?.flatten() {
            let name = tool.file_name().to_string_lossy().into_owned();
            if matches!(name.as_str(), "lean" | "leanir") {
                self.bind(false, &tool.path(), &format!("{bin}/{name}{REAL}"));
                self.bind(false, program, &format!("{bin}/{name}"));
            } else {
                self.bind(false, &tool.path(), &format!("{bin}/{name}"));
            }
        }
        Ok(self.add(["--remount-ro", &bin]))
    }

    pub fn env(&mut self, key: &str, value: &str) -> &mut Self {
        self.add(["--setenv", key, value])
    }

    /// Mounts a workspace. `source` is a file whose text comes from a copy outside, so that an edit
    /// during the run cannot mix two versions.
    pub fn view(&mut self, view: &View, sight: Sight, source: Option<(&str, &Path)>) -> &mut Self {
        self.bind(true, &view.tmp, "/tmp");
        self.bind(false, &view.toolchain, TOOLCHAIN);
        if sight != Sight::Declared {
            self.bind(false, &view.objects, OBJECTS);
        }
        for (inside, outside) in &view.extra {
            self.bind(matches!(sight, Sight::Command | Sight::Check), outside, inside);
        }
        match sight {
            Sight::Command | Sight::Check => {
                self.bind(true, &view.host, &view.root);
            }
            Sight::Project | Sight::Declared => {
                self.bind(false, &view.host, &view.root);
            }
        }
        if let Some(repository) = view.repository.as_ref().filter(|_| sight != Sight::Declared) {
            self.bind(false, &repository.dir.0.join("git"), &format!("{}/.git", view.root));
        }
        if let Some(lake) = &view.lake {
            self.bind(false, lake, &format!("{}/.lake", view.root));
        }
        for (name, dir) in &view.packages {
            self.bind(false, dir, &format!("{}/.lake/packages/{name}", view.root));
        }
        if let Some((inside, copy)) = source {
            self.bind(false, copy, inside);
        }
        self
    }

    /// The command, at a low priority and in a process group of its own.
    pub fn command(&self, cwd: &str, program: &str, args: &[String]) -> Command {
        use std::os::unix::process::CommandExt;
        let mut c = Command::new("bwrap");
        // An empty directory in the pod is not known here.
        c.args(&self.args).args(["--dir", cwd, "--chdir", cwd, "--", program]).args(args);
        c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        unsafe {
            c.pre_exec(|| {
                libc::setpriority(libc::PRIO_PROCESS, 0, 10);
                Ok(())
            });
        }
        c
    }
}

/// Memory of a process and its descendants that is their own rather than mapped from files.
pub fn memory_mb(pid: u32) -> u64 {
    let mut total = 0;
    let mut todo = vec![pid];
    while let Some(pid) = todo.pop() {
        if let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status")) {
            for line in status.lines() {
                if line.starts_with("RssAnon:") || line.starts_with("VmSwap:") {
                    total += line.split_whitespace().nth(1).and_then(|n| n.parse::<u64>().ok()).unwrap_or(0);
                }
            }
        }
        for task in std::fs::read_dir(format!("/proc/{pid}/task")).into_iter().flatten().flatten() {
            if let Ok(children) = std::fs::read_to_string(task.path().join("children")) {
                todo.extend(children.split_whitespace().filter_map(|c| c.parse::<u32>().ok()));
            }
        }
    }
    total / 1024
}
