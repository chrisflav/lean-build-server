//! Accepts clients, runs their commands, and cleans up.

use crate::compile::{Cmd, Compiler};
use crate::config::Config;
use crate::deps::{self, Deps};
use crate::net::{Listener, Stream, PING};
use crate::objects::Objects;
use crate::sandbox::{Bwrap, Repository, Sight, View, SOCKET, STATE, TOOLCHAIN};
use crate::wire::{self, Entry, Greeting, Hello, Kind, Source, Tree};
use crate::workspace::{self, Active, Blobs, Workspace};
use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, TrySendError};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime};

/// How long Git may take to read the list of a project's files.
const GIT_TIME: Duration = Duration::from_secs(10);

struct Server {
    config: Arc<Config>,
    token: Option<String>,
    compiler: Arc<Compiler>,
    deps: Deps,
    blobs: Blobs,
    workspaces: Mutex<HashMap<String, Weak<Workspace>>>,
    /// Imports by content hash, to order builds.
    headers: Mutex<HashMap<String, Arc<Vec<String>>>>,
    program: PathBuf,
}

pub fn serve(path: &str) -> Result<()> {
    let (config, token) = Config::load(path)?;
    let config = Arc::new(config);
    let data = &config.data_dir;
    for sub in ["run", "blobs", "results", "workspaces", "sources", "bases", "toolchains"] {
        fs::create_dir_all(data.join(sub)).with_context(|| data.join(sub).display().to_string())?;
    }
    let _lock = lock(&data.join("lock"))?;
    // Left by an earlier run.
    deps::remove_tree(&data.join("run"))?;
    fs::create_dir_all(data.join("run"))?;
    let objects = Arc::new(Objects::new(data)?);
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default();
    if fs::read_to_string(data.join("boot")).is_ok_and(|b| b != boot) {
        objects.verify_recent()?;
    }
    fs::write(data.join("boot"), boot)?;
    let server = Arc::new(Server {
        token,
        compiler: Arc::new(Compiler::new(config.clone(), objects.clone())),
        deps: Deps::new(config.clone(), objects),
        blobs: Blobs { dir: data.join("blobs") },
        workspaces: Mutex::default(),
        headers: Mutex::default(),
        program: std::env::current_exe()?,
        config: config.clone(),
    });
    let mut accepting = vec![];
    for address in &config.listen {
        let listener = Listener::bind(address)?;
        eprintln!("listening on {address}");
        let server = server.clone();
        accepting.push(std::thread::spawn(move || loop {
            match listener.accept() {
                Ok(stream) => {
                    let server = server.clone();
                    std::thread::spawn(move || server.client(stream));
                }
                Err(e) => {
                    eprintln!("accept: {e}");
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        }));
    }
    loop {
        if let Err(e) = server.clean() {
            eprintln!("cleaning up: {e:#}");
        }
        std::thread::sleep(Duration::from_secs(1800));
    }
}

fn lock(path: &Path) -> Result<fs::File> {
    let file = fs::File::create(path)?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        bail!("another server uses {}", path.parent().unwrap().display());
    }
    Ok(file)
}

type Writer = Arc<Mutex<Stream>>;

/// How much of a command's input is under way.
const INPUT_FRAMES: usize = 4;

/// Whether a list of tracked files is in Git's order. In any other, Git takes quadratic time to read it.
fn in_order(files: &[u8]) -> bool {
    let path = |entry: &[u8]| entry.iter().position(|b| *b == b'\t').map(|at| entry[at..].to_vec());
    files.split(|b| *b == 0).filter_map(path).is_sorted()
}

fn say(writer: &Writer, text: &str) {
    let _ = wire::send(&mut *writer.lock().unwrap(), Kind::Stderr, format!("lean-build-server: {text}\n").as_bytes());
}

impl Server {
    fn client(self: Arc<Self>, mut stream: Stream) {
        let Ok(copy) = stream.try_clone() else { return };
        let writer: Writer = Arc::new(Mutex::new(copy));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.session(&mut stream, &writer)));
        let result = result.unwrap_or_else(|_| Err(anyhow::anyhow!("internal error; see the server's log")));
        if let Err(e) = result {
            let _ = wire::send(&mut *writer.lock().unwrap(), Kind::Fail, format!("{e:#}").as_bytes());
        }
        stream.shutdown();
    }

    fn session(&self, stream: &mut Stream, writer: &Writer) -> Result<()> {
        // Short, so that strangers cannot make the server keep much.
        let (kind, data) = wire::recv_up_to(stream, 4096).context("not a build server client of this version")?;
        if kind != Kind::Greeting {
            bail!("not a build server client of this version");
        }
        let greeting: Greeting = serde_json::from_slice(&data)?;
        if let Some(token) = &self.token {
            // Comparing hashes takes the same time wherever they differ.
            if blake3::hash(token.as_bytes()) != blake3::hash(greeting.token.as_bytes()) {
                bail!("the token is wrong");
            }
        }
        if greeting.version != wire::VERSION {
            bail!("the client speaks protocol {}, the server {}", greeting.version, wire::VERSION);
        }
        let (kind, data) = wire::recv(stream)?;
        if kind != Kind::Hello {
            bail!("unexpected {kind:?} from the client");
        }
        let hello: Hello = wire::from_json(&data)?;
        if hello.status {
            let text = serde_json::to_vec_pretty(&self.status())?;
            wire::send(&mut *writer.lock().unwrap(), Kind::Stdout, &text)?;
            return wire::send(&mut *writer.lock().unwrap(), Kind::Exit, &0i32.to_be_bytes());
        }
        let over = Arc::new(AtomicBool::new(false));
        let ping = (Arc::downgrade(writer), over.clone());
        std::thread::spawn(move || loop {
            std::thread::sleep(PING);
            let Some(w) = ping.0.upgrade() else { return };
            if ping.1.load(Ordering::SeqCst) || wire::send(&mut *w.lock().unwrap(), Kind::Ping, &[]).is_err() {
                return;
            }
        });
        let once = hello.projectless.then(|| self.workspace(&hello)).transpose()?;
        let result = self.command(stream, writer, hello);
        if let Some(w) = once {
            let _ = deps::remove_tree(&w.dir);
        }
        over.store(true, Ordering::SeqCst);
        result
    }

    fn status(&self) -> serde_json::Value {
        let c = &self.compiler.counters;
        let n = |a: &std::sync::atomic::AtomicU64| a.load(Ordering::Relaxed);
        serde_json::json!({
            "scheduler": self.compiler.scheduler.describe(),
            "commands": n(&c.commands), "compiled": n(&c.compiled), "from_results": n(&c.from_results),
            "joined": n(&c.joined), "resumed": n(&c.resumed), "states_saved": n(&c.states_saved),
            "retried": n(&c.retried),
        })
    }

    fn workspace(&self, hello: &Hello) -> Result<Arc<Workspace>> {
        if hello.workspace.len() != 32 || !hello.workspace.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("bad workspace name");
        }
        // A copied checkout keeps its name but not its place.
        let id = blake3::hash(format!("{}\0{}", hello.workspace, hello.root).as_bytes()).to_hex()[..32].to_string();
        let mut all = self.workspaces.lock().unwrap();
        all.retain(|_, w| w.strong_count() > 0);
        if let Some(w) = all.get(&id).and_then(Weak::upgrade) {
            return Ok(w);
        }
        let w = Arc::new(Workspace::open(self.config.data_dir.join("workspaces").join(&id), id.clone())?);
        all.insert(id, Arc::downgrade(&w));
        Ok(w)
    }

    fn command(&self, stream: &mut Stream, writer: &Writer, hello: Hello) -> Result<()> {
        self.compiler.counters.commands.fetch_add(1, Ordering::Relaxed);
        let plain = |p: &str| p.starts_with('/') && wire::relative_parts(&p[1..]).is_ok();
        let reserved = ["/usr", "/lean", "/proc", "/dev", "/etc", "/bin", "/lib", "/lib64", "/nix", "/sbin"];
        let taken = |p: &str| reserved.iter().any(|r| p == *r || p.starts_with(&format!("{r}/")));
        if !plain(&hello.root) || !(plain(&hello.cwd) || hello.cwd == "/") || taken(&hello.root) {
            bail!("the build server cannot use a project at {:?}", hello.root);
        }
        let program = hello.argv.first().map(String::as_str).unwrap_or_default();
        if !matches!(program, "lake" | "lean") {
            bail!("unknown command {program:?}");
        }
        let args = &hello.argv[1..];
        let first = args.iter().map(String::as_str).find(|a| !a.starts_with('-')).unwrap_or_default();
        if (program == "lake" && first == "serve") || (program == "lean" && args.iter().any(|a| a == "--server")) {
            bail!("language servers are not supported by the build server yet; use `lake build` or `lake env lean`");
        }
        let workspace = self.workspace(&hello)?;
        deps::touch(&workspace.dir);
        let repository = self.repository(stream, writer, &hello)?;
        let (tree, _active) = self.synchronize(stream, writer, &hello, &workspace)?;
        // Its own scope, so that a slow download counts as progress and not as silence.
        let toolchain = self.deps.toolchain(hello.toolchain.as_deref(), &|t| say(writer, t))?;
        let updating = program == "lake" && matches!(first, "update" | "upgrade");
        let manifest =
            if updating { None } else { crate::safefs::read(&workspace.project(), "lake-manifest.json").ok() };
        let (all, raw) = manifest.map_or(Ok(Default::default()), |m| deps::packages(&m))?;
        let base = self.deps.base(&all, &raw, &toolchain, &|t| say(writer, t))?;
        let mounted = base.as_ref().map(|b| b.packages.clone()).unwrap_or_default();
        let mut own = vec![];
        for p in all.iter().filter(|p| !mounted.contains_key(&p.name)) {
            own.push((p.clone(), self.deps.source(p, &|t| say(writer, t))?));
        }
        if !updating && !hello.projectless {
            workspace.install(&mut workspace.lock(), &own, &mounted)?;
        }

        let words: Vec<&str> = args.iter().map(String::as_str).filter(|a| !a.starts_with('-')).collect();
        let cache = program == "lake" && matches!(words[..], ["exe" | "exec", "cache", "get" | "get!" | "get-", ..]);
        let code = if cache && mounted.contains_key("mathlib") {
            say(writer, "Mathlib is already compiled on the build server; there is nothing to download");
            0
        } else {
            let scratch = self.compiler.scratch()?;
            let mut view = View {
                root: hello.root.clone(),
                host: workspace.project(),
                tmp: scratch.0.join("tmp"),
                lake: None,
                toolchain: toolchain.dir.clone(),
                objects: self.compiler.objects.dir().to_path_buf(),
                packages: mounted,
                extra: BTreeMap::new(),
                repository: None,
            };
            // In the repository's own directory, such as that of the hooks, there would be nothing to start in.
            let within = hello.cwd.starts_with(&format!("{}/.git/", hello.root));
            if let Some(known) = repository.filter(|_| !within) {
                match self.stand_in_repository(&known) {
                    Ok(made) => view.repository = Some(Arc::new(made)),
                    Err(e) => say(writer, &format!("Git does not work in this command: {e:#}")),
                }
                // A command may have put a link here, which must not lead bubblewrap elsewhere.
                crate::safefs::directory(&workspace.project(), ".git")?;
            }
            for (i, e) in hello.extra.iter().enumerate() {
                // A program of the system, which the server has itself.
                if !plain(&e.path) || taken(&e.path) {
                    continue;
                }
                match view.place(&e.path) {
                    Some(crate::sandbox::Place::Open(root, rel)) => {
                        crate::safefs::write(&root, &rel, &e.text, false)?;
                    }
                    Some(_) => {}
                    None => {
                        let to = scratch.0.join(format!("extra-{i}"));
                        fs::write(&to, &e.text)?;
                        view.extra.insert(e.path.clone(), to);
                    }
                }
            }
            let network = self.config.network_for_update && updating;
            let cmd = Arc::new(Cmd {
                weights: self.weights(&tree, &workspace),
                workspace: workspace.clone(),
                view,
                base,
                toolchain: toolchain.clone(),
                over: AtomicBool::new(false),
                settled: AtomicBool::new(false),
                done_with: Mutex::default(),
                notes: Mutex::default(),
            });
            let (confirm, confirmed) = std::sync::mpsc::channel();
            let code = self.execute(stream, writer, &hello, &cmd, &scratch.0, network, confirm);
            cmd.over.store(true, Ordering::SeqCst);
            if let Err(e) = self.compiler.tidy(&cmd) {
                eprintln!("{}: tidying up: {e:#}", workspace.id);
            }
            match code? {
                Some(code) => {
                    cmd.notes.lock().unwrap().iter().for_each(|n| say(writer, n));
                    report(writer, &confirmed, &workspace, hello.projectless)?;
                    cmd.settled.store(true, Ordering::SeqCst);
                    code
                }
                None => return Ok(()),
            }
        };
        if hello.want_sources && !hello.projectless {
            for p in &all {
                if hello.sources.get(&p.name).is_none_or(|r| *r != p.rev && r != "own") {
                    self.send_sources(writer, p)?;
                }
            }
        }
        wire::send(&mut *writer.lock().unwrap(), Kind::Exit, &code.to_be_bytes())
    }

    /// What the client knows of its Git repository.
    fn repository(&self, stream: &mut Stream, writer: &Writer, hello: &Hello) -> Result<Option<Vec<u8>>> {
        let Some(hash) = hello.repository.as_deref().filter(|_| !hello.projectless) else { return Ok(None) };
        workspace::Blobs::check(hash)?;
        if !self.blobs.has(hash) {
            wire::send(&mut *writer.lock().unwrap(), Kind::Repository, &[])?;
            loop {
                match wire::recv(stream)? {
                    (Kind::Ping, _) => {}
                    (Kind::Repository, data) => break self.blobs.put(&wire::unpack(&data)?)?,
                    (kind, _) => bail!("unexpected {kind:?} from the client"),
                }
            }
        }
        Ok(Some(self.blobs.get(hash)?))
    }

    /// Makes a repository without contents that knows the commit and the tracked files.
    fn stand_in_repository(&self, known: &[u8]) -> Result<Repository> {
        let split = known.iter().position(|b| *b == b'\n').context("no line with the commit")?;
        let (commit, files) = (std::str::from_utf8(&known[..split])?, &known[split + 1..]);
        if !commit.is_empty() && !deps::is_revision(commit) {
            bail!("unknown kind of commit {commit:?}");
        }
        if known.len() > wire::MAX_REPOSITORY || !in_order(files) {
            bail!("the list of tracked files is too long or not in order");
        }
        let made = Repository { dir: self.compiler.scratch()?, hash: blake3::hash(known).to_hex().to_string() };
        let dir = made.dir.0.join("git");
        fs::create_dir_all(dir.join("objects"))?;
        fs::create_dir_all(dir.join("refs"))?;
        let head = if commit.is_empty() { "ref: refs/heads/main" } else { commit };
        fs::write(dir.join("HEAD"), format!("{head}\n"))?;
        let list = made.dir.0.join("tracked");
        fs::write(&list, files)?;
        let mut git = Command::new("git");
        git.args(["update-index", "-z", "--index-info"]).env("GIT_DIR", &dir).current_dir(&made.dir.0);
        let mut child = git.stdin(fs::File::open(&list)?).stderr(Stdio::piped()).spawn().context("cannot run git")?;
        // It runs outside of the sandbox, on what a client sent.
        let until = Instant::now() + GIT_TIME;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() > until {
                let _ = child.kill();
                child.wait()?;
                bail!("git took too long");
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        if !status.success() {
            let mut text = String::new();
            let _ = child.stderr.take().unwrap().read_to_string(&mut text);
            bail!("{}", text.trim());
        }
        Ok(made)
    }

    fn synchronize(
        &self,
        stream: &mut Stream,
        writer: &Writer,
        hello: &Hello,
        w: &Arc<Workspace>,
    ) -> Result<(Tree, Active)> {
        let mut state = w.lock();
        let active = w.begin(&mut state, hello.scanned)?;
        if hello.projectless || wire::tree_digest(&state.tree) == hello.tree {
            wire::send(&mut *writer.lock().unwrap(), Kind::TreeKnown, &[])?;
            return Ok((state.tree.clone(), active));
        }
        let mut next = |want: Kind| loop {
            let (kind, data) = wire::recv(stream)?;
            if kind == want || (want == Kind::Blob && kind == Kind::BlobsDone) {
                return Ok::<_, anyhow::Error>((kind, data));
            } else if kind != Kind::Ping {
                bail!("unexpected {kind:?} from the client");
            }
        };
        wire::send(&mut *writer.lock().unwrap(), Kind::NeedManifest, &[])?;
        let tree: Tree = wire::from_json(&next(Kind::Manifest)?.1)?;
        w.sync(&mut state, tree.clone(), &self.blobs, &mut |missing| {
            wire::send_json(&mut *writer.lock().unwrap(), Kind::NeedBlobs, &missing)?;
            loop {
                match next(Kind::Blob)? {
                    (Kind::BlobsDone, _) => return Ok(()),
                    (_, data) => self.blobs.put(&wire::unpack(&data)?)?,
                }
            }
        })?;
        wire::send(&mut *writer.lock().unwrap(), Kind::TreeKnown, &[])?;
        Ok((tree, active))
    }

    fn weights(&self, tree: &Tree, w: &Workspace) -> HashMap<String, f64> {
        let mut files = HashMap::new();
        for (path, entry) in tree {
            let (Some(module), Entry::File { hash, .. }) = (path.strip_suffix(".lean"), entry) else { continue };
            let known = self.headers.lock().unwrap().get(hash).cloned();
            let size = fs::metadata(w.project().join(path)).map_or(0, |m| m.len());
            let imports = match known {
                Some(i) => i,
                None => {
                    let text = crate::safefs::read(&w.project(), path).unwrap_or_default();
                    let i = Arc::new(workspace::imports(&String::from_utf8_lossy(&text)));
                    self.headers.lock().unwrap().insert(hash.clone(), i.clone());
                    i
                }
            };
            let module = module.replace('/', ".");
            let past = self.compiler.scheduler.past(&format!("build:{module}")).map(|p| p.seconds).filter(|s| *s > 0.0);
            files.insert(module, (imports.to_vec(), past.unwrap_or(1.0 + size as f64 / 3000.0)));
        }
        workspace::weights(&files)
    }

    /// Runs the command. `None` if the client went away.
    #[allow(clippy::too_many_arguments)]
    fn execute(
        &self,
        stream: &mut Stream,
        writer: &Writer,
        hello: &Hello,
        cmd: &Arc<Cmd>,
        scratch: &Path,
        network: bool,
        confirm: Sender<u64>,
    ) -> Result<Option<i32>> {
        let socket = scratch.join("sock");
        // Socket paths are limited to 107 bytes, so by way of the open directory.
        let dir = fs::File::open(scratch)?;
        let listener = UnixListener::bind(format!("/proc/self/fd/{}/sock", dir.as_raw_fd()))
            .with_context(|| socket.display().to_string())?;
        {
            let (compiler, cmd) = (self.compiler.clone(), Arc::downgrade(cmd));
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Some(cmd) = cmd.upgrade().filter(|c| !c.over.load(Ordering::SeqCst)) else { return };
                    let Ok(stream) = stream else {
                        std::thread::sleep(Duration::from_millis(50));
                        continue;
                    };
                    let compiler = compiler.clone();
                    std::thread::spawn(move || {
                        if let Err(e) = compiler.serve(stream, &cmd) {
                            if !cmd.over.load(Ordering::SeqCst) {
                                eprintln!("{}: {e:#}", cmd.workspace.id);
                            }
                        }
                    });
                }
            });
        }
        let _end = End { cmd: cmd.clone(), dir };
        let mut b = Bwrap::new(&self.config, network);
        b.view(&cmd.view, Sight::Command, None);
        b.stand_in(&cmd.toolchain.dir, &self.program)?;
        b.bind(true, &socket, SOCKET);
        b.bind(false, &cmd.workspace.dir.join("state"), STATE);
        for (k, v) in &hello.env {
            b.env(k, v);
        }
        // Lake starts as many modules as it has threads; the scheduler picks among them.
        b.env("LEAN_NUM_THREADS", &(4 * self.config.cores).max(64).to_string());
        b.env("LAKE_ARTIFACT_CACHE", "false").env("MATHLIB_NO_CACHE_ON_UPDATE", "1");
        let mut command = b.command(&hello.cwd, &format!("{TOOLCHAIN}/bin/{}", hello.argv[0]), &hello.argv[1..]);
        let mut child = command.stdin(Stdio::piped()).spawn().context("cannot run bwrap")?;
        // From here on a client may leave its output unread for long, as with `| less`. If it is gone,
        // the thread that reads from it notices, and ends all sending.
        stream.wait_for_reader()?;
        let (to_input, input) = std::sync::mpsc::sync_channel::<Vec<u8>>(INPUT_FRAMES);
        let mut child_input = child.stdin.take().unwrap();
        let ready = writer.clone();
        std::thread::spawn(move || {
            let more = || wire::send(&mut *ready.lock().unwrap(), Kind::MoreInput, &[]).is_ok();
            // Some in advance, for the time an answer takes.
            for _ in 0..INPUT_FRAMES {
                more();
            }
            // A command that does not read its input is no error.
            while input.recv().is_ok_and(|data| child_input.write_all(&data).is_ok()) && more() {}
        });
        let out = [
            (child.stdout.take().map(|s| Box::new(s) as Box<dyn Read + Send>), Kind::Stdout),
            (child.stderr.take().map(|s| Box::new(s) as Box<dyn Read + Send>), Kind::Stderr),
        ];
        let lost = Arc::new(AtomicBool::new(false));
        let closed = [Kind::Stdout, Kind::Stderr].map(|kind| (kind, Arc::new(AtomicBool::new(false))));
        let pumps: Vec<_> = out
            .into_iter()
            .map(|(from, kind)| {
                let (mut from, writer, lost, closed) = (from.unwrap(), writer.clone(), lost.clone(), closed.clone());
                let closed = closed.into_iter().find(|c| c.0 == kind).unwrap().1;
                std::thread::spawn(move || {
                    let mut buf = [0u8; 65536];
                    while let Ok(n) = from.read(&mut buf) {
                        if n == 0 || closed.load(Ordering::SeqCst) {
                            return;
                        }
                        if wire::send(&mut *writer.lock().unwrap(), kind, &buf[..n]).is_err() {
                            lost.store(true, Ordering::SeqCst);
                            return;
                        }
                    }
                })
            })
            .collect();
        let mut incoming = stream.try_clone()?;
        let gone = lost.clone();
        std::thread::spawn(move || {
            let mut to_input = Some(to_input);
            loop {
                match wire::recv(&mut incoming) {
                    Ok((Kind::Stdin, data)) => {
                        // Full only if the client sends more than it was asked for.
                        if matches!(to_input.as_ref().map(|i| i.try_send(data)), Some(Err(TrySendError::Full(_)))) {
                            break;
                        }
                    }
                    Ok((Kind::StdinEof, _)) => to_input = None,
                    Ok((Kind::Confirm, time)) => {
                        let time = time.try_into().map_or(0, u64::from_be_bytes);
                        let _ = confirm.send(time);
                    }
                    // Closing it lets the command end by itself, and keep the files it wrote.
                    Ok((Kind::OutputClosed, which)) => {
                        closed[usize::from(which == [2])].1.store(true, Ordering::SeqCst)
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            gone.store(true, Ordering::SeqCst);
            incoming.shutdown();
        });
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if lost.load(Ordering::SeqCst) {
                cmd.over.store(true, Ordering::SeqCst);
                let _ = child.kill();
                child.wait()?;
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        pumps.into_iter().for_each(|p| drop(p.join()));
        Ok(Some(status.code().unwrap_or(137)))
    }

    /// Sends a dependency's sources, for searching in the pod. Compiled files stay here.
    fn send_sources(&self, writer: &Writer, p: &deps::Package) -> Result<()> {
        let root = self.deps.source(p, &|_| ())?;
        let mut files = vec![];
        let mut size = 0;
        let send = |files: Vec<(String, Vec<u8>)>, last: bool| {
            let sizes = files.iter().map(|(name, data)| (name.clone(), data.len() as u64)).collect();
            let source = Source { package: p.name.clone(), rev: p.rev.clone(), files: sizes, last };
            let data: Vec<u8> = files.into_iter().flat_map(|(_, data)| data).collect();
            wire::send_with_data(writer, Kind::Source, &source, &data)
        };
        let mut todo = vec![(root, String::new())];
        while let Some((dir, prefix)) = todo.pop() {
            for item in fs::read_dir(&dir)?.flatten() {
                let Some(name) = item.file_name().to_str().map(String::from) else { continue };
                let kind = item.file_type()?;
                if kind.is_dir() && name != ".git" {
                    todo.push((item.path(), format!("{prefix}{name}/")));
                } else if kind.is_file() && item.metadata()?.len() < 4 << 20 {
                    let data = fs::read(item.path())?;
                    size += data.len();
                    files.push((format!("{prefix}{name}"), data));
                    if size > 2 << 20 {
                        send(std::mem::take(&mut files), false)?;
                        size = 0;
                    }
                }
            }
        }
        send(files, true)
    }

    fn clean(&self) -> Result<()> {
        let data = &self.config.data_dir;
        let days = Duration::from_secs(self.config.keep_days * 86_400);
        let old = |p: &Path| {
            let time = fs::symlink_metadata(p).and_then(|m| m.modified()).unwrap_or(SystemTime::now());
            time.elapsed().is_ok_and(|age| age > days)
        };
        let list = |p: PathBuf| fs::read_dir(p).into_iter().flatten().flatten().map(|e| e.path()).collect::<Vec<_>>();
        for w in list(data.join("workspaces")) {
            let name = w.file_name().unwrap().to_string_lossy().into_owned();
            // Held while deleting, so that no client opens it meanwhile.
            let all = self.workspaces.lock().unwrap();
            if old(&w) && all.get(&name).is_none_or(|w| w.strong_count() == 0) {
                deps::remove_tree(&w)?;
            }
        }
        for b in list(data.join("bases")) {
            let name = b.file_name().unwrap().to_string_lossy().into_owned();
            if old(&b) && self.deps.forget(&name) {
                deps::remove_tree(&b)?;
            }
        }
        for d in list(data.join("blobs")) {
            for f in list(d).into_iter().filter(|f| old(f)) {
                let _ = fs::remove_file(f);
            }
        }
        for s in list(data.join("sources")).into_iter().flat_map(list) {
            if old(&s) {
                deps::remove_tree(&s)?;
            }
        }
        self.compiler.clean()?;
        let states = list(data.join("workspaces")).into_iter().flat_map(|w| list(w.join("state"))).collect();
        shrink(states, "fits", self.config.snapshots_gb << 30)
    }
}

/// Sends the files that changed in the project, and notes them once the client has them. Until
/// then another command's client may be told of them.
fn report(writer: &Writer, confirmed: &Receiver<u64>, workspace: &Workspace, projectless: bool) -> Result<()> {
    if workspace.unchanged(projectless, None)? {
        return Ok(());
    }
    let confirm = || {
        wire::send(&mut *writer.lock().unwrap(), Kind::Confirm, &[])?;
        confirmed.recv().context("the client went away")
    };
    // First its output has to be read, which may take long. Others need not wait for that.
    confirm()?;
    let _turn = workspace.reporting();
    let found = workspace.changes(projectless)?;
    for f in &found {
        wire::send_with_data(writer, Kind::File, &f.change, &f.data)?;
    }
    let time = confirm()?;
    workspace.delivered(found, time)
}

/// Ends the thread that serves a command's compiles, however the command ended.
struct End {
    cmd: Arc<Cmd>,
    dir: fs::File,
}

impl Drop for End {
    fn drop(&mut self) {
        self.cmd.over.store(true, Ordering::SeqCst);
        // It waits for a connection.
        let _ = UnixStream::connect(format!("/proc/self/fd/{}/sock", self.dir.as_raw_fd()));
    }
}

/// Deletes the least recently used directories until the rest fits. `mark` is touched on use.
fn shrink(dirs: Vec<PathBuf>, mark: &str, limit: u64) -> Result<()> {
    let mut all = vec![];
    let mut total = 0;
    for dir in dirs {
        let mut size = 0;
        let mut todo = vec![dir.clone()];
        while let Some(d) = todo.pop() {
            for e in fs::read_dir(&d).into_iter().flatten().flatten() {
                match e.metadata() {
                    Ok(m) if m.is_dir() => todo.push(e.path()),
                    Ok(m) => size += m.len(),
                    Err(_) => {}
                }
            }
        }
        // Without the mark it is being written.
        let Ok(used) = fs::metadata(dir.join(mark)).and_then(|m| m.modified()) else { continue };
        total += size;
        all.push((used, size, dir));
    }
    all.sort();
    for (_, size, dir) in all {
        if total <= limit {
            break;
        }
        deps::remove_tree(&dir)?;
        total -= size;
    }
    Ok(())
}
