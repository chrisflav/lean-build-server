//! What the pods run as `lake` and `lean`: it sends the project's files and the command to the
//! server, relays input and output, and applies the changes the command made to project files.

use crate::net::{Stream, PING};
use crate::safefs;
use crate::wire::{self, Change, Entry, Extra, Greeting, Hello, Kind, Source, Tree};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

const MAX_FILES: usize = 60_000;
const MAX_BYTES: u64 = 1 << 30;
/// The exit code for trouble with the server rather than with the command (`EX_TEMPFAIL`).
pub const TROUBLE: i32 = 75;

#[derive(Default, Deserialize)]
struct Settings {
    address: Option<String>,
    token: Option<String>,
    token_file: Option<String>,
    wait_seconds: Option<u64>,
    sources: Option<bool>,
}

fn settings() -> Result<Settings> {
    let path = std::env::var("LBS_CONFIG").unwrap_or_else(|_| "/etc/lean-build-server/client.toml".into());
    let mut s: Settings = match fs::read_to_string(&path) {
        Ok(text) => toml::from_str(&text).with_context(|| path.clone())?,
        Err(_) => Settings::default(),
    };
    let var = |name: &str| std::env::var(name).ok();
    s.address = var("LBS_ADDRESS").or(s.address);
    s.token = var("LBS_TOKEN").or(s.token);
    s.token_file = var("LBS_TOKEN_FILE").or(s.token_file);
    if let Some(v) = var("LBS_WAIT_SECONDS") {
        s.wait_seconds = Some(v.parse().context("LBS_WAIT_SECONDS")?);
    }
    if let Some(v) = var("LBS_SOURCES") {
        s.sources = Some(v != "0");
    }
    if s.token.is_none() {
        if let Some(file) = &s.token_file {
            s.token = Some(fs::read_to_string(file).with_context(|| file.clone())?.trim().to_string());
        }
    }
    Ok(s)
}

fn connect(s: &Settings) -> Result<Stream> {
    let address = s.address.as_deref().context("no server is configured: set LBS_ADDRESS")?;
    let until = Instant::now() + Duration::from_secs(s.wait_seconds.unwrap_or(120));
    let mut told = false;
    loop {
        match Stream::connect(address) {
            Ok(mut stream) => {
                let greeting = Greeting { version: wire::VERSION, token: s.token.clone().unwrap_or_default() };
                wire::send(&mut stream, Kind::Greeting, &serde_json::to_vec(&greeting)?)?;
                return Ok(stream);
            }
            Err(e) if Instant::now() < until => {
                if !told {
                    let _ = writeln!(std::io::stderr(), "lean-build-server: waiting for the server at {address} ({e})");
                    told = true;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
            Err(e) => bail!("cannot reach the server at {address}: {e}"),
        }
    }
}

pub fn status() -> Result<i32> {
    let s = settings()?;
    let mut stream = connect(&s)?;
    wire::send_json(&mut stream, Kind::Hello, &hello(&s, true))?;
    loop {
        match wire::recv(&mut stream)? {
            (Kind::Stdout, data) => std::io::stdout().write_all(&data)?,
            (Kind::Exit, _) => return Ok(0),
            (Kind::Fail, data) => bail!("{}", String::from_utf8_lossy(&data)),
            _ => {}
        }
    }
}

fn hello(s: &Settings, status: bool) -> Hello {
    Hello {
        status,
        workspace: String::new(),
        root: String::new(),
        cwd: String::new(),
        argv: vec![],
        env: BTreeMap::new(),
        toolchain: None,
        projectless: false,
        extra: vec![],
        tree: String::new(),
        repository: None,
        scanned: 0,
        sources: BTreeMap::new(),
        want_sources: s.sources.unwrap_or(true),
    }
}

pub fn run(tool: &str, mut args: Vec<String>) -> Result<i32> {
    let s = settings()?;
    let mut toolchain = std::env::var("ELAN_TOOLCHAIN").ok().filter(|t| !t.is_empty());
    if args.first().is_some_and(|a| a.starts_with('+')) {
        toolchain = Some(args.remove(0)[1..].to_string());
    }
    let cwd = std::env::current_dir()?;
    let start = lake_dir(tool, &args).map_or_else(|| cwd.clone(), |d| cwd.join(d));
    let start = fs::canonicalize(&start).unwrap_or(start);
    let cwd = fs::canonicalize(&cwd)?;
    let creates = tool == "lake" && matches!(args.first().map(String::as_str), Some("new" | "init"));
    let root = if creates { None } else { project_root(&start) };
    let projectless = root.is_none();
    let root = root.unwrap_or_else(|| cwd.clone());

    let mut index = Index::load(&root, projectless);
    let scanned = nanos(SystemTime::now());
    let mut tree = if projectless { Tree::new() } else { index.scan(&root)? };
    if toolchain.is_none() {
        toolchain = fs::read_to_string(root.join("lean-toolchain")).ok().map(|t| t.trim().to_string());
    }
    let mut h = hello(&s, false);
    h.workspace = index.workspace.clone();
    h.root = text(&root)?;
    h.cwd = text(&cwd)?;
    h.toolchain = toolchain;
    h.projectless = projectless;
    h.extra = extra_files(&args, &cwd, &root, projectless)?;
    h.tree = wire::tree_digest(&tree);
    let mut repo = if projectless { None } else { repository(&root) };
    h.repository = repo.as_deref().map(|r| blake3::hash(r).to_hex().to_string());
    h.scanned = scanned as u64;
    h.sources = held_sources(&root);
    h.argv = std::iter::once(tool.to_string()).chain(args).collect();
    // Others may be secrets, so they are named one by one.
    let more = std::env::var("LBS_ENV").unwrap_or_default();
    h.env = std::env::vars()
        .filter(|(k, _)| {
            let common =
                (k.starts_with("LEAN_") || k.starts_with("LAKE_")) && !k.contains("KEY") && !k.contains("TOKEN");
            common || more.split(',').any(|m| m == k)
        })
        .filter(|(k, _)| !matches!(k.as_str(), "LEAN_SYSROOT" | "LAKE_HOME" | "LAKE" | "LEAN"))
        .collect();

    for tries in 1..=10 {
        if let Some(code) = attempt(&s, &h, &root, &tree, repo.as_deref().unwrap_or_default())? {
            index.save(&root);
            return Ok(code);
        }
        // The project was edited while it was sent.
        std::thread::sleep(std::time::Duration::from_millis(50 * tries));
        h.scanned = nanos(SystemTime::now()) as u64;
        tree = index.scan(&root)?;
        h.tree = wire::tree_digest(&tree);
        repo = repository(&root);
        h.repository = repo.as_deref().map(|r| blake3::hash(r).to_hex().to_string());
    }
    bail!("the files of this project keep changing while they are sent")
}

/// Runs the command once. `None` if a file changed before the server had it.
fn attempt(s: &Settings, h: &Hello, root: &Path, tree: &Tree, repository: &[u8]) -> Result<Option<i32>> {
    let mut stream = connect(s)?;
    wire::send_json(&mut stream, Kind::Hello, h)?;
    let writer = Arc::new(Mutex::new(stream.try_clone()?));
    {
        let writer = writer.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(PING);
            if wire::send(&mut *writer.lock().unwrap(), Kind::Ping, &[]).is_err() {
                return;
            }
        });
    }
    let lost = "the connection to the server was lost; the command was stopped";
    let mut announced = Announced::Nothing;
    let mut contents = vec![];
    let mut incomplete = false;
    let mut unread = [false; 2];
    let mut notes = Notes(vec![]);
    let (more, wanted) = std::sync::mpsc::channel();
    let mut wanted = Some(wanted);
    loop {
        let (kind, data) = wire::recv(&mut stream).context(lost)?;
        match kind {
            Kind::Ping => continue,
            Kind::Fail if data == wire::CHANGED.as_bytes() => return Ok(None),
            Kind::Fail => bail!("{}", String::from_utf8_lossy(&data)),
            Kind::TreeKnown => {}
            Kind::NeedManifest => {
                wire::send_json(&mut *writer.lock().unwrap(), Kind::Manifest, tree)?;
                continue;
            }
            Kind::Repository => {
                let data = lz4_flex::compress_prepend_size(repository);
                wire::send(&mut *writer.lock().unwrap(), Kind::Repository, &data)?;
                continue;
            }
            Kind::NeedBlobs => send_blobs(&writer, root, tree, wire::from_json(&data)?)?,
            Kind::Stdout => {
                let mut out = std::io::stdout().lock();
                if !unread[0] {
                    if let Err(e) = out.write_all(&data).and_then(|_| out.flush()) {
                        unread[0] = true;
                        if e.kind() != ErrorKind::BrokenPipe {
                            notes.0.push(format!("could not write the output: {e}"));
                            incomplete = true;
                        }
                        wire::send(&mut *writer.lock().unwrap(), Kind::OutputClosed, &[1])?;
                    }
                }
            }
            Kind::Stderr => {
                if !unread[1] && std::io::stderr().write_all(&data).is_err() {
                    unread[1] = true;
                    wire::send(&mut *writer.lock().unwrap(), Kind::OutputClosed, &[2])?;
                }
            }
            Kind::MoreInput => {
                let _ = more.send(());
                continue;
            }
            Kind::File => announced = Announced::Change(wire::from_json(&data)?),
            Kind::Source => announced = Announced::Source(wire::from_json(&data)?),
            Kind::Data => contents.extend(wire::unpack(&data)?),
            // Everything before this is applied.
            Kind::Confirm => {
                let now = nanos(SystemTime::now()) as u64;
                wire::send(&mut *writer.lock().unwrap(), Kind::Confirm, &now.to_be_bytes())?;
                continue;
            }
            Kind::Exit => {
                let code = i32::from_be_bytes(data[..4].try_into()?);
                return Ok(Some(if incomplete && code == 0 { TROUBLE } else { code }));
            }
            _ => bail!("unexpected {kind:?} from the server"),
        }
        // Not earlier: if files changed while they were sent, the input is needed for another attempt.
        if kind == Kind::TreeKnown {
            if let Some(wanted) = wanted.take() {
                pump_stdin(writer.clone(), reads_input(&h.argv).then_some(wanted));
            }
        }
        match &announced {
            Announced::Change(change) if contents.len() as u64 >= change.size => {
                // One file that cannot be written should not cost the others.
                if let Err(e) = apply(root, change, &contents, &mut notes) {
                    notes.0.push(format!("could not write {}: {e:#}", change.path));
                    incomplete = true;
                }
            }
            Announced::Source(source) if contents.len() as u64 >= source.files.iter().map(|f| f.1).sum() => {
                store_source(root, source, &contents)?
            }
            _ => continue,
        }
        announced = Announced::Nothing;
        contents.clear();
    }
}

fn text(path: &Path) -> Result<String> {
    Ok(path.to_str().with_context(|| format!("{path:?} is not valid UTF-8"))?.to_string())
}

fn lake_dir(tool: &str, args: &[String]) -> Option<String> {
    if tool != "lake" {
        return None;
    }
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--" {
            return None;
        } else if a == "-d" || a == "--dir" {
            return it.next().cloned();
        } else if let Some(d) = a.strip_prefix("--dir=").or_else(|| a.strip_prefix("-d=")) {
            return Some(d.to_string());
        } else if !a.starts_with('-') {
            // Lake's own options may follow the command, a tool's options follow `env` and `exe`.
            if matches!(a.as_str(), "env" | "exe" | "exec") {
                return None;
            }
        }
    }
    None
}

/// The nearest directory with a Lake configuration or a toolchain file, but never a dependency.
fn project_root(from: &Path) -> Option<PathBuf> {
    let from = match text(from).ok()?.split_once("/.lake/") {
        Some((outer, _)) => PathBuf::from(outer),
        None => from.to_path_buf(),
    };
    let has = |names: &[&str]| {
        let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
        from.ancestors().find(|d| names.iter().any(|n| d.join(n).is_file())).map(Path::to_path_buf)
    };
    has(&["lakefile.toml", "lakefile.lean"]).or_else(|| has(&["lean-toolchain"]))
}

/// The commit and the tracked files, for programs on the server that ask Git for them. Nothing else of
/// the repository leaves the pod: its configuration may hold access tokens.
fn repository(root: &Path) -> Option<Vec<u8>> {
    let git = |args: &[&str]| {
        let out =
            Command::new("git").arg("-C").arg(root).args(args).stdin(Stdio::null()).stderr(Stdio::null()).output();
        out.ok().filter(|o| o.status.success()).map(|o| o.stdout)
    };
    let files = git(&["ls-files", "--stage", "-z"])?;
    let commit = git(&["rev-parse", "--verify", "-q", "HEAD"]).unwrap_or_else(|| b"\n".to_vec());
    // The server's stand-in knows only the usual kind of hashes, with 40 digits.
    let first = files.split(|b| *b == b' ').nth(1);
    let usual = matches!(commit.len(), 1 | 41) && first.is_none_or(|hash| hash.len() == 40);
    Some([commit, files].concat()).filter(|r| usual && r.len() <= wire::MAX_REPOSITORY)
}

fn extra_files(args: &[String], cwd: &Path, root: &Path, projectless: bool) -> Result<Vec<Extra>> {
    let mut out = vec![];
    let mut seen = BTreeSet::new();
    for a in args {
        let Ok(path) = fs::canonicalize(cwd.join(a)) else { continue };
        let outside = projectless || !path.starts_with(root) || path.starts_with(root.join(".lake"));
        let system = ["/usr", "/bin", "/etc", "/lib", "/nix"].iter().any(|d| path.starts_with(d));
        if !path.is_file() || !outside || system || path.starts_with(root.join(".lake/packages")) {
            continue;
        }
        // The path as the command will use it, so that messages name it the same way.
        let named = normal(&cwd.join(a));
        if fs::metadata(&path)?.len() < 64 << 20 && seen.insert(named.clone()) {
            out.push(Extra { path: text(&named)?, text: fs::read(&path)? });
        }
    }
    Ok(out)
}

fn normal(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

/// Remembers file hashes between runs, and names this checkout to the server.
#[derive(Default, Serialize, Deserialize)]
struct Index {
    workspace: String,
    /// Where this checkout is. A copy of it, in another pod or directory, is another one, even if
    /// it was copied with this file.
    #[serde(default)]
    place: String,
    files: BTreeMap<String, Stamp>,
    #[serde(skip)]
    changed: bool,
    #[serde(skip)]
    keep: bool,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Stamp {
    size: u64,
    mtime: i128,
    inode: u64,
    hash: String,
}

impl Index {
    fn path(root: &Path) -> PathBuf {
        root.join(".lake/build-server.json")
    }

    fn load(root: &Path, projectless: bool) -> Index {
        let mut index: Index = if projectless {
            Index::default()
        } else {
            fs::read(Self::path(root)).ok().and_then(|d| serde_json::from_slice(&d).ok()).unwrap_or_default()
        };
        index.keep = !projectless;
        let place = Self::place(root);
        if index.workspace.is_empty() || index.place != place {
            index.place = place;
            let mut noise = [0u8; 16];
            if fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut noise)).is_err() {
                noise[..4].copy_from_slice(&std::process::id().to_ne_bytes());
            }
            index.workspace = blake3::hash(&noise).to_hex()[..32].to_string();
            index.changed = true;
        }
        index
    }

    fn place(root: &Path) -> String {
        let host = fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
        let id = fs::metadata(root).map_or((0, 0), |m| (m.dev(), m.ino()));
        format!("{} {} {}", host.trim(), id.0, id.1)
    }

    fn save(&self, root: &Path) {
        if !self.keep || !self.changed {
            return;
        }
        // Only a cache: a checkout that cannot be written to works without it.
        let path = Self::path(root);
        let tmp = path.with_extension(format!("tmp{}", std::process::id()));
        let write = || -> Result<()> {
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(&tmp, serde_json::to_vec(self)?)?;
            Ok(fs::rename(&tmp, &path)?)
        };
        let _ = write();
    }

    fn scan(&mut self, root: &Path) -> Result<Tree> {
        let mut tree = Tree::new();
        let mut files = BTreeMap::new();
        let mut bytes = 0;
        let now = nanos(SystemTime::now());
        let mut todo = vec![(root.to_path_buf(), String::new())];
        while let Some((dir, prefix)) = todo.pop() {
            let mut empty = true;
            for item in fs::read_dir(&dir).with_context(|| dir.display().to_string())? {
                let item = item?;
                empty = false;
                let name = item.file_name();
                let Some(name) = name.to_str() else { continue };
                if matches!(name, ".git" | ".lake") || name.starts_with(".lbs-") {
                    continue;
                }
                let rel = format!("{prefix}{name}");
                let kind = item.file_type()?;
                if kind.is_dir() {
                    todo.push((item.path(), rel + "/"));
                } else if kind.is_symlink() {
                    if let Some(target) = fs::read_link(item.path())?.to_str() {
                        tree.insert(rel, Entry::Link { target: target.into() });
                    }
                } else if kind.is_file() {
                    let meta = match item.metadata() {
                        Ok(m) => m,
                        Err(e) if e.kind() == ErrorKind::NotFound => continue,
                        Err(e) => return Err(e.into()),
                    };
                    bytes += meta.len();
                    let mtime = meta.mtime() as i128 * 1_000_000_000 + meta.mtime_nsec() as i128;
                    let old = self
                        .files
                        .get(&rel)
                        .filter(|o| o.size == meta.len() && o.mtime == mtime && o.inode == meta.ino());
                    let stamp = match old {
                        Some(o) => o.clone(),
                        None => {
                            let Ok(data) = fs::read(item.path()) else {
                                bail!("cannot read {}", item.path().display());
                            };
                            let hash = blake3::hash(&data).to_hex().to_string();
                            Stamp { size: meta.len(), mtime, inode: meta.ino(), hash }
                        }
                    };
                    let exec = meta.permissions().mode() & 0o100 != 0;
                    tree.insert(rel.clone(), Entry::File { hash: stamp.hash.clone(), exec });
                    // A file hashed right after it was written may change again within the same tick.
                    if now - mtime > 2_000_000_000 {
                        files.insert(rel, stamp);
                    }
                }
                if tree.len() > MAX_FILES || bytes > MAX_BYTES {
                    bail!(
                        "{} holds more than {MAX_FILES} files or {} MB; is it a Lean project?",
                        root.display(),
                        MAX_BYTES >> 20
                    );
                }
            }
            if let (true, Some(rel)) = (empty, prefix.strip_suffix('/')) {
                tree.insert(rel.to_string(), Entry::Dir);
            }
        }
        self.changed |= files != self.files;
        self.files = files;
        Ok(tree)
    }
}

fn nanos(t: SystemTime) -> i128 {
    t.duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as i128)
}

fn send_blobs(writer: &Mutex<Stream>, root: &Path, tree: &Tree, wanted: Vec<String>) -> Result<()> {
    let wanted: BTreeSet<String> = wanted.into_iter().collect();
    let mut sent = BTreeSet::new();
    for (path, entry) in tree {
        let Entry::File { hash, .. } = entry else { continue };
        if !wanted.contains(hash) || !sent.insert(hash) {
            continue;
        }
        // The server hashes what it gets, so an edit or deletion in this moment is noticed there.
        let data = fs::read(root.join(path)).unwrap_or_default();
        wire::send(&mut *writer.lock().unwrap(), Kind::Blob, &lz4_flex::compress_prepend_size(&data))?;
    }
    wire::send(&mut *writer.lock().unwrap(), Kind::BlobsDone, &[])
}

/// What the contents that arrive belong to.
enum Announced {
    Nothing,
    Change(Change),
    Source(Source),
}

/// Whether a command may read its input. Others must leave it alone, as in
/// `while read f; do lake env lean $f; done`.
fn reads_input(argv: &[String]) -> bool {
    let words: Vec<&str> = argv.iter().map(String::as_str).collect();
    let lean = |args: &[&str]| args.is_empty() || args.iter().any(|a| matches!(*a, "--stdin" | "--run" | "-r"));
    match words[..] {
        ["lean", ref args @ ..] | ["lake", "env", "lean", ref args @ ..] => lean(args),
        ["lake", ref args @ ..] => {
            args.iter().any(|a| matches!(*a, "env" | "exe" | "exec" | "run" | "script" | "lean"))
        }
        _ => true,
    }
}

/// Messages for the end. While files arrive, other commands wait, so nothing is printed then: it
/// may take until somebody reads it.
struct Notes(Vec<String>);

impl Drop for Notes {
    fn drop(&mut self) {
        for note in &self.0 {
            let _ = writeln!(std::io::stderr(), "lean-build-server: {note}");
        }
    }
}

/// Sends the input as the server asks for it. Without `wanted` there is none.
fn pump_stdin(writer: Arc<Mutex<Stream>>, wanted: Option<Receiver<()>>) {
    std::thread::spawn(move || {
        let Some(wanted) = wanted else {
            let _ = wire::send(&mut *writer.lock().unwrap(), Kind::StdinEof, &[]);
            return;
        };
        let mut buf = [0u8; 65536];
        while wanted.recv().is_ok() {
            let n = std::iter::repeat_with(|| std::io::stdin().read(&mut buf))
                .find(|r| !r.as_ref().is_err_and(|e| e.kind() == ErrorKind::Interrupted))
                .map_or(0, |r| r.unwrap_or(0));
            let kind = if n == 0 { Kind::StdinEof } else { Kind::Stdin };
            if wire::send(&mut *writer.lock().unwrap(), kind, &buf[..n]).is_err() || n == 0 {
                return;
            }
        }
    });
}

/// Applies a change the command made, unless the file was edited here in the meantime.
fn apply(root: &Path, change: &Change, data: &[u8], notes: &mut Notes) -> Result<()> {
    let parts = wire::relative_parts(&change.path)?;
    let path = root.join(&change.path);
    // Something put here instead of a directory is the user's as well, and links are not followed.
    let blocked = (1..parts.len()).any(|n| {
        let above = fs::symlink_metadata(root.join(parts[..n].join("/")));
        above.is_ok_and(|m| !m.is_dir())
    });
    let now = if blocked { None } else { current(&path) };
    // A directory that is no longer empty is no news either.
    let dir = !blocked && fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir());
    let kept = dir && now.is_none() && change.before == Some(Entry::Dir) && change.after.is_none();
    if !blocked && now == change.after || kept || (dir && change.after == Some(Entry::Dir)) {
        return Ok(());
    }
    if (now != change.before && !change.sent.contains(&now)) || (blocked && change.after.is_some()) {
        notes.0.push(format!("{} was changed here and by the command; kept the version here", change.path));
        return Ok(());
    }
    match &change.after {
        None => safefs::remove(root, &change.path),
        Some(Entry::Link { target }) => safefs::link(root, &change.path, target),
        Some(Entry::Dir) => safefs::directory(root, &change.path).map(drop),
        Some(Entry::File { exec, .. }) => {
            let mode = fs::symlink_metadata(&path).ok().filter(|m| m.is_file()).map(|m| m.permissions().mode() & 0o666);
            safefs::write(root, &change.path, data, *exec)?;
            if let Some(mode) = mode {
                fs::set_permissions(&path, fs::Permissions::from_mode(if *exec { mode | 0o111 } else { mode }))?;
            }
            Ok(())
        }
    }
}

fn current(path: &Path) -> Option<Entry> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.is_symlink() {
        return Some(Entry::Link { target: fs::read_link(path).ok()?.to_str()?.into() });
    }
    if meta.is_dir() {
        return fs::read_dir(path).ok()?.next().is_none().then_some(Entry::Dir);
    }
    if !meta.is_file() {
        return None;
    }
    let hash = blake3::hash(&fs::read(path).ok()?).to_hex().to_string();
    Some(Entry::File { hash, exec: meta.permissions().mode() & 0o100 != 0 })
}

const MARK: &str = ".build-server-rev";

/// Dependencies present here, so that the server sends only the missing sources.
fn held_sources(root: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for item in fs::read_dir(root.join(".lake/packages")).into_iter().flatten().flatten() {
        let Some(name) = item.file_name().to_str().map(String::from) else { continue };
        if name.starts_with('.') {
            continue;
        }
        // A checkout that did not come from the server is the user's own and stays.
        let rev = fs::read_to_string(item.path().join(MARK)).unwrap_or_else(|_| "own".into());
        out.insert(name, rev.trim().to_string());
    }
    out
}

fn store_source(root: &Path, source: &Source, mut contents: &[u8]) -> Result<()> {
    wire::relative_parts(&source.package)?;
    let packages = root.join(".lake/packages");
    let tmp = packages.join(format!(".{}-{}", source.package, std::process::id()));
    for (path, size) in &source.files {
        let (data, rest) = contents.split_at(*size as usize);
        contents = rest;
        wire::relative_parts(path)?;
        let to = tmp.join(path);
        fs::create_dir_all(to.parent().unwrap())?;
        fs::write(to, data)?;
    }
    if source.last {
        fs::create_dir_all(&tmp)?;
        fs::write(tmp.join(MARK), &source.rev)?;
        let to = packages.join(&source.package);
        if to.exists() {
            fs::remove_dir_all(&to)?;
        }
        fs::rename(&tmp, &to)?;
    }
    Ok(())
}
