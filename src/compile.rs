//! One call of `lean`: from the shared results if anyone compiled the same inputs before, together
//! with whoever is compiling them right now, or by running it when it is its turn.

use crate::config::Config;
use crate::deps::{self, Base, Digest, Toolchain};
use crate::objects::Objects;
use crate::safefs;
use crate::sandbox::{Bwrap, Place, Sight, View, LIBRARIES, OUT, PROJECT, STATE, TOOLCHAIN};
use crate::sched::{Class, Permit, Request, Scheduler};
use crate::wire::{self, ExecReply, Kind, ToolCall};
use crate::workspace::Workspace;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// A running `lake` or `lean` command.
pub struct Cmd {
    pub workspace: Arc<Workspace>,
    pub view: View,
    pub base: Option<Arc<Base>>,
    pub toolchain: Arc<Toolchain>,
    pub weights: HashMap<String, f64>,
    pub over: AtomicBool,
    /// Setup files of compiles that went well, which nobody needs any more.
    pub done_with: Mutex<Vec<String>>,
}

#[derive(Default)]
pub struct Counters {
    pub commands: AtomicU64,
    pub compiled: AtomicU64,
    pub from_results: AtomicU64,
    pub joined: AtomicU64,
    pub resumed: AtomicU64,
    pub states_saved: AtomicU64,
    pub retried: AtomicU64,
}

pub struct Compiler {
    pub config: Arc<Config>,
    pub scheduler: Arc<Scheduler>,
    pub objects: Arc<Objects>,
    pub counters: Counters,
    jobs: Mutex<HashMap<String, Arc<Job>>>,
    files: Mutex<HashMap<FileId, Digest>>,
    next: AtomicU64,
}

/// A file's identity for as long as nobody writes to it.
type FileId = (u64, u64, u64, i64, i64);

/// The result of a shared compile. `None` if the file turned out to read others while it is
/// elaborated: then everyone has to compile it in their own project.
type Compiled = Option<Arc<Outcome>>;

#[derive(Default)]
struct Job {
    waiting: AtomicUsize,
    done: Mutex<Option<Result<Compiled, String>>>,
    signal: Condvar,
}

#[derive(Serialize, Deserialize)]
struct Outcome {
    code: i32,
    stdout: String,
    stderr: String,
    seconds: f64,
    /// Output files: tag, name in the directory of the tag, digest of the content.
    files: Vec<(String, String, String)>,
}

/// A module compile as Lake asks for it.
struct Plan {
    module: String,
    source: String,
    text: Vec<u8>,
    /// The arguments with outputs redirected.
    args: Vec<String>,
    /// Where each kind of output belongs: tag and original path.
    outputs: Vec<(&'static str, String)>,
    env: BTreeMap<String, String>,
    cwd: String,
    key: String,
    /// Names the saved state this compile may use: everything but the text and the imports.
    slot: String,
    sight: Sight,
    /// The setup file and its place in the project.
    setup: (String, Vec<u8>),
    /// The imports in the project, by path in it: the digests that went into the key.
    inputs: BTreeMap<String, String>,
}

/// Lean is told where outputs go with these, all taking a value.
const OUTPUTS: [(&str, &str); 4] = [("-o", "o"), ("-i", "i"), ("-c", "c"), ("-b", "b")];
const VALUED: [&str; 8] = ["-R", "-D", "-M", "-T", "-j", "-s", "-t", "-E"];

/// Whether elaborating this file may depend on files other than its imports.
fn reads_files(text: &str) -> bool {
    let any = |words: &[&str]| words.iter().any(|w| text.contains(w));
    any(&["include_str", "include_bytes"])
        || (any(&[
            "#eval",
            "run_cmd",
            "run_elab",
            "run_tac",
            "run_meta",
            "by_elab",
            "elab ",
            "elab_rules",
            "initialize",
        ]) && any(&["IO.FS", "IO.Process", "readFile", "FilePath", "getEnv"]))
}

impl Compiler {
    pub fn new(config: Arc<Config>, objects: Arc<Objects>) -> Compiler {
        let history = config.data_dir.join("history.json");
        let scheduler = Scheduler::new(config.cores, config.memory_mb, config.default_job_memory_mb, history);
        Compiler {
            config,
            scheduler,
            objects,
            counters: Counters::default(),
            jobs: Mutex::default(),
            files: Mutex::default(),
            next: AtomicU64::new(0),
        }
    }

    pub fn scratch(&self) -> Result<Scratch> {
        let n = self.number();
        let dir = self.config.data_dir.join("run").join(n.to_string());
        fs::create_dir_all(dir.join("tmp"))?;
        Ok(Scratch(dir))
    }

    /// Answers one call of the stand-in.
    pub fn serve(self: &Arc<Self>, mut stream: UnixStream, cmd: &Arc<Cmd>) -> Result<()> {
        let (_, data) = wire::recv(&mut stream)?;
        let call: ToolCall = wire::from_json(&data)?;
        let answer = self.answer(&mut stream, cmd, &call);
        if let Err(e) = &answer {
            let _ = wire::send(&mut stream, Kind::Fail, format!("{e:#}").as_bytes());
        }
        answer
    }

    fn answer(self: &Arc<Self>, stream: &mut UnixStream, cmd: &Arc<Cmd>, call: &ToolCall) -> Result<()> {
        if call.args.iter().any(|a| a == "--server" || a == "--worker" || a.starts_with("--worker=")) {
            bail!("the build server does not run language servers");
        }
        if call.tool == "lean" {
            if let Some(plan) = self.plan(cmd, call)? {
                let gone = || cmd.over.load(Ordering::SeqCst) || hung_up(stream);
                let setup = plan.setup.0.clone();
                let outcome = self.compile(cmd, plan, &gone)?;
                let Some((outcome, outputs)) = outcome else { return Ok(()) };
                self.install(cmd, &outcome, &outputs)?;
                if outcome.code == 0 {
                    cmd.done_with.lock().unwrap().push(setup);
                }
                let here = |text: &str| moved(text, PROJECT, &cmd.view.root);
                wire::send(stream, Kind::Stdout, here(&outcome.stdout).as_bytes())?;
                wire::send(stream, Kind::Stderr, here(&outcome.stderr).as_bytes())?;
                return wire::send(stream, Kind::Exit, &outcome.code.to_be_bytes());
            }
        }
        self.run_in_place(stream, cmd, call)
    }

    /// Lets the stand-in run the tool in the command's own sandbox, once it is its turn.
    fn run_in_place(self: &Arc<Self>, stream: &mut UnixStream, cmd: &Arc<Cmd>, call: &ToolCall) -> Result<()> {
        self.unlink_outputs(cmd, call)?;
        let check = self.check(cmd, call);
        let source = call.args.iter().find(|a| a.ends_with(".lean")).cloned().unwrap_or_else(|| call.tool.clone());
        let name = format!("check:{source}");
        let request = Request {
            workspace: cmd.workspace.id.clone(),
            name: name.clone(),
            class: if call.tool == "leanir" { Class::Build } else { Class::Check },
            weight: 0.0,
            memory_mb: self.scheduler.expected_mb(&name),
        };
        let permit = {
            let gone = || cmd.over.load(Ordering::SeqCst) || hung_up(stream);
            match self.scheduler.acquire(request, &gone) {
                Some(p) => p,
                None => return Ok(()),
            }
        };
        let mut args = call.args.clone();
        let mut resumed = false;
        // A state is only good for the imports it was made with, and this run reads them from the
        // project. So nothing in this checkout may replace them before it is over.
        let mut loading = None;
        let taken = format!("run-{}", self.number());
        let taken_dir = cmd.workspace.dir.join("state").join(&taken);
        if let Some(plan) = &check {
            loading = Some(cmd.workspace.loading());
            if self.take_state(cmd, &plan.slot, &taken_dir, None) {
                args.push(format!("--incr-load={STATE}/{taken}/state"));
                self.counters.resumed.fetch_add(1, Ordering::Relaxed);
                resumed = true;
            } else {
                loading = None;
            }
        }
        self.counters.compiled.fetch_add(1, Ordering::Relaxed);
        let pid = peer(stream);
        let started = Instant::now();
        wire::send_json(stream, Kind::Exec, &ExecReply { args, threads: Some(permit.threads) })?;
        if let Some(pid) = pid {
            permit.watch(pid);
        }
        // The tool inherits the connection, so it ends when the tool does.
        stream.set_read_timeout(None)?;
        let _ = stream.read(&mut [0u8; 1]);
        permit.unwatch();
        let seconds = started.elapsed().as_secs_f64();
        drop(loading);
        if resumed {
            let _ = deps::remove_tree(&taken_dir);
        }
        permit.record(!resumed);
        drop(permit);
        if let Some(plan) = check {
            if !cmd.over.load(Ordering::SeqCst) {
                self.save_later(cmd, plan, seconds, resumed);
            }
        }
        Ok(())
    }

    /// The tool writes its outputs itself, which it cannot do through links into the store.
    fn unlink_outputs(&self, cmd: &Cmd, call: &ToolCall) -> Result<()> {
        for (i, arg) in call.args.iter().enumerate() {
            let output = i > 0 && OUTPUTS.iter().any(|(flag, _)| *flag == call.args[i - 1]);
            let Some(Place::Open(root, rel)) = cmd.view.place(&absolute(&call.cwd, arg)) else { continue };
            let Some(digest) = fs::read_link(root.join(&rel)).ok().and_then(|t| Objects::linked(&t)) else { continue };
            if output {
                safefs::remove(&root, &rel)?;
            } else if call.tool == "leanir" {
                // Its arguments do not say which of the files it writes.
                safefs::write(&root, &rel, &fs::read(self.objects.path(&digest))?, false)?;
            }
        }
        Ok(())
    }

    /// A plain `lean File.lean`, as from `lake env lean`: what is needed to save its state.
    fn check(&self, cmd: &Cmd, call: &ToolCall) -> Option<Plan> {
        if call.tool != "lean" || !cmd.toolchain.saves_state {
            return None;
        }
        let mut source = None;
        let mut args = call.args.iter();
        let mut rest: Vec<&str> = vec![];
        while let Some(a) = args.next() {
            if VALUED.contains(&a.as_str()) || a == "--setup" {
                rest.extend([a.as_str(), args.next()?]);
            } else if a.starts_with("-D")
                || a.starts_with("-j")
                || a.starts_with("--setup=")
                || a == "--json"
                || a == "-q"
            {
                rest.push(a);
            } else if !a.starts_with('-') && a.ends_with(".lean") && source.is_none() {
                source = Some(a.clone());
            } else {
                return None;
            }
        }
        let source = absolute(&call.cwd, &source?);
        let text = cmd.view.place(&source)?.read().ok()?;
        if reads_files(&String::from_utf8_lossy(&text)) {
            return None;
        }
        // `lake lean` passes a temporary setup file, which will be gone when the state is saved.
        if rest.iter().any(|a| a.starts_with("--setup")) {
            return None;
        }
        let slot = slot(cmd, &source, &rest, &call.env, &[]);
        Some(Plan {
            module: String::new(),
            source,
            text,
            args: call.args.clone(),
            outputs: vec![],
            env: call.env.clone(),
            cwd: call.cwd.clone(),
            key: String::new(),
            slot,
            sight: Sight::Project,
            setup: Default::default(),
            inputs: BTreeMap::new(),
        })
    }

    /// Understands a module compile. `None` for any other use of `lean`, which runs in place.
    fn plan(&self, cmd: &Cmd, call: &ToolCall) -> Result<Option<Plan>> {
        let (mut args, mut outputs, mut rest) = (vec![], vec![], vec![]);
        let (mut source, mut setup) = (None, None);
        let mut it = call.args.iter();
        while let Some(a) = it.next() {
            if let Some((_, tag)) = OUTPUTS.iter().find(|(f, _)| f == a) {
                let Some(to) = it.next() else { return Ok(None) };
                let to = absolute(&call.cwd, to);
                let Some((_, name)) = to.rsplit_once('/') else { return Ok(None) };
                args.extend([a.clone(), format!("{OUT}/{tag}/{name}")]);
                outputs.push((*tag, to));
            } else if a == "--setup" {
                let Some(file) = it.next() else { return Ok(None) };
                setup = Some(absolute(&call.cwd, file));
                args.extend([a.clone(), file.clone()]);
            } else if VALUED.contains(&a.as_str()) {
                let Some(v) = it.next() else { return Ok(None) };
                args.extend([a.clone(), v.clone()]);
                rest.extend([a.as_str(), v.as_str()]);
            } else if a == "--json" || a == "-q" || a.starts_with("-D") {
                args.push(a.clone());
                rest.push(a.as_str());
            } else if !a.starts_with('-') && a.ends_with(".lean") && source.is_none() {
                source = Some(absolute(&call.cwd, a));
                args.push(a.clone());
            } else {
                return Ok(None);
            }
        }
        let (Some(source), Some(setup)) = (source, setup) else { return Ok(None) };
        if !outputs.iter().any(|(tag, _)| *tag == "o") {
            return Ok(None);
        }
        let place = |p: &str| cmd.view.place(p).with_context(|| format!("{p} is outside the project"));
        // A linked source file is Lake's to deal with; compiling it in place always works.
        let Ok(text) = place(&source)?.read() else { return Ok(None) };
        let Place::Open(root, setup_rel) = place(&setup)? else { return Ok(None) };
        if root != cmd.view.host {
            return Ok(None);
        }
        let setup_text = safefs::read(&root, &setup_rel)?;
        let setup: serde_json::Value = serde_json::from_slice(&setup_text).context("setup file")?;
        let module = setup.get("name").and_then(|n| n.as_str()).unwrap_or(&source).to_string();

        let mut h = blake3::Hasher::new();
        let mut put = |bytes: &[u8]| {
            h.update(&(bytes.len() as u64).to_le_bytes());
            h.update(bytes);
        };
        // The place of the checkout is no input: it is compiled at `PROJECT`.
        let neutral = |text: &str| moved(text, &cmd.view.root, PROJECT);
        put(b"compile 3");
        put(cmd.toolchain.id.as_bytes());
        put(neutral(&call.cwd).as_bytes());
        for a in &args {
            put(neutral(a).as_bytes());
        }
        for (k, v) in call.env.iter().filter(|(k, _)| *k != "LEAN_NUM_THREADS") {
            put(k.as_bytes());
            put(neutral(v).as_bytes());
        }
        put(&text);
        // The setup names every file the compile loads: imports, plugins, libraries.
        put(neutral(&serde_json::to_string(&setup)?).as_bytes());
        let mut files = vec![];
        paths(&setup, &mut files);
        let mut inputs = BTreeMap::new();
        for f in files {
            let digest = match cmd.view.place(f) {
                Some(Place::Open(root, rel)) if root == cmd.view.host => {
                    let Some(digest) = self.object(&root, &rel) else { return Ok(None) };
                    inputs.insert(rel, hex(&digest));
                    digest
                }
                Some(Place::Fixed(_)) => match self.digest(cmd, f) {
                    Some(digest) => digest,
                    None => return Ok(None),
                },
                _ => return Ok(None),
            };
            put(&digest);
        }
        let text_ref = String::from_utf8_lossy(&text);
        let sight = if reads_files(&text_ref) { Sight::Project } else { Sight::Declared };
        let key = h.finalize().to_hex().to_string();
        let mut plain = setup.clone();
        if let Some(o) = plain.as_object_mut() {
            o.remove("importArts");
        }
        let slot = slot(cmd, &source, &rest, &call.env, serde_json::to_string(&plain)?.as_bytes());
        Ok(Some(Plan {
            module,
            source,
            text,
            args,
            outputs,
            env: call.env.clone(),
            cwd: call.cwd.clone(),
            key,
            slot,
            sight,
            setup: (setup_rel, setup_text),
            inputs,
        }))
    }

    fn digest(&self, cmd: &Cmd, inside: &str) -> Option<Digest> {
        let place = cmd.view.place(inside)?;
        if let (Place::Fixed(_), Some(base)) = (&place, &cmd.base) {
            let key = inside.strip_prefix(&cmd.view.root).and_then(|r| r.strip_prefix("/.lake/packages/"));
            if let Some(d) = key.and_then(|k| base.digests.get(k)) {
                return Some(*d);
            }
        }
        if let Place::Open(root, rel) = &place {
            return self.object(root, rel);
        }
        let path = place.path();
        let meta = fs::symlink_metadata(&path).ok().filter(|m| m.is_file())?;
        let id = file_id(&meta);
        if let Some(d) = self.files.lock().unwrap().get(&id) {
            return Some(*d);
        }
        let digest = *blake3::hash(&place.read().ok()?).as_bytes();
        self.remember(id, digest);
        Some(digest)
    }

    /// Keeps the content a project's file has now under its digest. Compiles read this and not the
    /// project's file, which another command in the same checkout may replace at any time.
    fn object(&self, root: &Path, rel: &str) -> Option<Digest> {
        if let Some(digest) = fs::read_link(root.join(rel)).ok().and_then(|t| Objects::linked(&t)) {
            return self
                .objects
                .need([digest.as_str()])
                .then(|| blake3::Hash::from_hex(&digest).ok())?
                .map(|h| *h.as_bytes());
        }
        let id = file_id(&fs::symlink_metadata(root.join(rel)).ok().filter(|m| m.is_file())?);
        if let Some(d) = self.files.lock().unwrap().get(&id).copied() {
            if self.objects.need([hex(&d).as_str()]) {
                return Some(d);
            }
        }
        let data = safefs::read(root, rel).ok()?;
        let digest = *blake3::Hash::from_hex(self.objects.put(&data).ok()?).ok()?.as_bytes();
        // The digest is of what was read, which need not be what `id` stood for.
        let now = fs::symlink_metadata(root.join(rel)).ok()?;
        if file_id(&now) == id {
            self.remember(id, digest);
        }
        Some(digest)
    }

    fn number(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }

    fn remember(&self, id: FileId, digest: Digest) {
        let mut files = self.files.lock().unwrap();
        if files.len() > 2_000_000 {
            files.clear();
        }
        files.insert(id, digest);
    }

    fn result_dir(&self, key: &str) -> PathBuf {
        self.config.data_dir.join("results").join(&key[..2]).join(&key[2..])
    }

    fn stored(&self, key: &str) -> Option<Arc<Outcome>> {
        let dir = self.result_dir(key);
        let meta = dir.join("outcome.json");
        let outcome: Outcome = serde_json::from_slice(&fs::read(&meta).ok()?).ok()?;
        if !self.objects.need(outcome.files.iter().map(|f| f.2.as_str())) {
            return None;
        }
        deps::touch(&meta);
        // Results that were of use a second time are kept longer.
        let _ = fs::write(dir.join("reused"), "");
        Some(Arc::new(outcome))
    }

    /// Compiles a module, or takes part in the compile that is under way. `None` if `gone`.
    #[allow(clippy::type_complexity)]
    fn compile(
        self: &Arc<Self>,
        cmd: &Arc<Cmd>,
        mut plan: Plan,
        gone: &dyn Fn() -> bool,
    ) -> Result<Option<(Arc<Outcome>, Vec<(&'static str, String)>)>> {
        let outputs = plan.outputs.clone();
        if plan.sight == Sight::Declared && !self.result_dir(&plan.key).join("reads-files").exists() {
            match self.compile_shared(cmd, clone(&plan), gone)? {
                None => return Ok(None),
                Some(Some(outcome)) => return Ok(Some((outcome, outputs))),
                Some(None) => {}
            }
        }
        // It may read anything in the project, so its result says nothing about other projects.
        plan.sight = Sight::Project;
        plan.key = format!("{}-{}", &plan.key[..16], self.number());
        let outcome = self.compile_shared(cmd, plan, gone)?;
        Ok(outcome.flatten().map(|o| (o, outputs)))
    }

    /// `None` if `gone`.
    fn compile_shared(
        self: &Arc<Self>,
        cmd: &Arc<Cmd>,
        plan: Plan,
        gone: &dyn Fn() -> bool,
    ) -> Result<Option<Compiled>> {
        if let Some(found) = self.stored(&plan.key) {
            self.counters.from_results.fetch_add(1, Ordering::Relaxed);
            return Ok(Some(Some(found)));
        }
        let key = plan.key.clone();
        let job = {
            let mut jobs = self.jobs.lock().unwrap();
            match jobs.get(&key).filter(|j| j.waiting.load(Ordering::SeqCst) > 0) {
                Some(job) => {
                    job.waiting.fetch_add(1, Ordering::SeqCst);
                    self.counters.joined.fetch_add(1, Ordering::Relaxed);
                    job.clone()
                }
                None => {
                    let job = Arc::new(Job::default());
                    job.waiting.store(1, Ordering::SeqCst);
                    jobs.insert(key.clone(), job.clone());
                    let (this, cmd, job2) = (self.clone(), cmd.clone(), job.clone());
                    // Its own thread: the job must survive the command that started it, and
                    // bubblewrap dies with the thread that started bubblewrap.
                    std::thread::spawn(move || {
                        let run =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| this.lead(&cmd, plan, &job2)));
                        let result = match run {
                            Ok(r) => r.map_err(|e| format!("{e:#}")),
                            Err(_) => Err("the build server failed on this file; see its log".into()),
                        };
                        let mut jobs = this.jobs.lock().unwrap();
                        if jobs.get(&key).is_some_and(|j| Arc::ptr_eq(j, &job2)) {
                            jobs.remove(&key);
                        }
                        drop(jobs);
                        *job2.done.lock().unwrap() = Some(result);
                        job2.signal.notify_all();
                    });
                    job
                }
            }
        };
        let mut done = job.done.lock().unwrap();
        let result = loop {
            if let Some(result) = &*done {
                break Some(result.clone());
            }
            if gone() {
                break None;
            }
            done = job.signal.wait_timeout(done, Duration::from_millis(200)).unwrap().0;
        };
        drop(done);
        job.waiting.fetch_sub(1, Ordering::SeqCst);
        match result {
            None => Ok(None),
            Some(Ok(compiled)) => Ok(Some(compiled)),
            Some(Err(e)) => bail!("{e}"),
        }
    }

    /// Runs a compile to its end, on behalf of everyone waiting for it.
    fn lead(self: &Arc<Self>, cmd: &Arc<Cmd>, plan: Plan, job: &Job) -> Result<Compiled> {
        let name = format!("build:{}", plan.module);
        let mut attempts = 0;
        loop {
            let request = Request {
                workspace: cmd.workspace.id.clone(),
                name: name.clone(),
                class: Class::Build,
                weight: cmd.weights.get(&plan.module).copied().unwrap_or(0.0),
                memory_mb: self.scheduler.expected_mb(&name),
            };
            let cancelled = || job.waiting.load(Ordering::SeqCst) == 0;
            let permit = self.scheduler.acquire(request, &cancelled).context("cancelled")?;
            let scratch = self.scratch()?;
            let state = scratch.0.join("state");
            let resumed = cmd.toolchain.saves_state
                && plan.sight == Sight::Declared
                && self.take_state(cmd, &plan.slot, &state, Some(&plan.inputs));
            let load = resumed.then(|| format!("--incr-load={STATE}/state"));
            let ran = self.run(cmd, &plan, &scratch, load, &permit, &cancelled)?;
            if cancelled() {
                bail!("cancelled");
            }
            let evicted = permit.was_evicted();
            permit.record(!resumed && ran.code.is_some());
            drop(permit);
            let Some(code) = ran.code else {
                attempts += 1;
                self.counters.retried.fetch_add(1, Ordering::Relaxed);
                if evicted && attempts < 4 {
                    continue;
                }
                // Not a property of the inputs, so not to be remembered.
                return Ok(Some(Arc::new(Outcome {
                    code: 137,
                    stdout: ran.stdout,
                    stderr: format!("{}lean was killed, probably because it used too much memory\n", ran.stderr),
                    seconds: ran.seconds,
                    files: vec![],
                })));
            };
            let missing = |s: &str| s.to_lowercase().contains("no such file or directory");
            if code != 0 && plan.sight == Sight::Declared && (missing(&ran.stdout) || missing(&ran.stderr)) {
                let dir = self.result_dir(&plan.key);
                fs::create_dir_all(&dir)?;
                fs::write(dir.join("reads-files"), "")?;
                return Ok(None);
            }
            self.counters.compiled.fetch_add(1, Ordering::Relaxed);
            if resumed {
                self.counters.resumed.fetch_add(1, Ordering::Relaxed);
            }
            let share = plan.sight == Sight::Declared && (!resumed || self.config.share_incremental);
            let outcome = self.store(&plan.key, code, &ran, &scratch, share)?;
            if plan.sight == Sight::Declared {
                self.save_later(cmd, plan, ran.seconds, resumed);
            }
            return Ok(Some(outcome));
        }
    }

    /// The project as this compile may see it: its imports as they were when the key was made.
    fn freeze(&self, cmd: &Cmd, plan: &Plan, to: &Path) -> Result<()> {
        fs::create_dir_all(to)?;
        for (rel, digest) in &plan.inputs {
            let path = to.join(rel);
            fs::create_dir_all(path.parent().unwrap())?;
            let object = self.objects.path(digest);
            if fs::hard_link(&object, &path).is_err() {
                fs::copy(&object, &path).with_context(|| format!("the stored copy of {rel}"))?;
            }
        }
        let setup = to.join(&plan.setup.0);
        fs::create_dir_all(setup.parent().unwrap())?;
        fs::write(setup, moved(&String::from_utf8_lossy(&plan.setup.1), &cmd.view.root, PROJECT))?;
        // Places to mount on.
        for name in cmd.view.packages.keys() {
            fs::create_dir_all(to.join(".lake/packages").join(name))?;
        }
        let below = |p: &str| p.strip_prefix(&cmd.view.root)?.strip_prefix('/').map(|r| to.join(r));
        if let Some(cwd) = below(&plan.cwd) {
            fs::create_dir_all(cwd)?;
        }
        if let Some(source) = below(&plan.source) {
            fs::create_dir_all(source.parent().unwrap())?;
            fs::write(source, "")?;
        }
        Ok(())
    }

    fn run(
        &self,
        cmd: &Cmd,
        plan: &Plan,
        scratch: &Scratch,
        state: Option<String>,
        permit: &Permit,
        stop: &dyn Fn() -> bool,
    ) -> Result<Ran> {
        let out = scratch.0.join("out");
        for (_, tag) in OUTPUTS {
            fs::create_dir_all(out.join(tag))?;
        }
        let copy = scratch.0.join("source.lean");
        fs::write(&copy, &plan.text)?;
        let mut view = cmd.view.clone();
        view.tmp = scratch.0.join("tmp");
        // The copy takes the place of these files, whose originals go away with the command.
        view.extra.clear();
        let mut b = Bwrap::new(&self.config, false);
        if plan.sight == Sight::Declared {
            view.host = scratch.0.join("frozen");
            self.freeze(cmd, plan, &view.host)?;
            view.root = PROJECT.to_string();
        }
        let inside = |text: &str| moved(text, &cmd.view.root, &view.root);
        b.view(&view, plan.sight, Some((&inside(&plan.source), &copy)));
        b.bind(true, &out, OUT);
        fs::create_dir_all(scratch.0.join("state"))?;
        b.bind(state.is_none(), &scratch.0.join("state"), STATE);
        for (k, v) in &plan.env {
            b.env(k, &inside(v));
        }
        b.env("LD_LIBRARY_PATH", LIBRARIES);
        b.env("LEAN_NUM_THREADS", &permit.threads.to_string());
        let mut args: Vec<String> = plan.args.iter().map(|a| inside(a)).collect();
        args.extend(state);
        let started = Instant::now();
        let mut child = b
            .command(&inside(&plan.cwd), &format!("{TOOLCHAIN}/bin/lean"), &args)
            .spawn()
            .context("cannot run bwrap")?;
        permit.watch(child.id());
        let (mut stdout, mut stderr) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
        let (o, e) = std::thread::scope(|s| {
            let o = s.spawn(move || {
                let mut b = vec![];
                let _ = stdout.read_to_end(&mut b);
                b
            });
            let e = s.spawn(move || {
                let mut b = vec![];
                let _ = stderr.read_to_end(&mut b);
                b
            });
            let mut stopped = false;
            while !exited(child.id()) {
                if !stopped && stop() {
                    stopped = true;
                    let _ = child.kill();
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            (o.join().unwrap(), e.join().unwrap())
        });
        permit.unwatch();
        let status = child.wait()?;
        // Bubblewrap reports a signal in its child as 128 and the signal's number.
        let code = status.code().filter(|c| *c < 128 && status.signal().is_none());
        let text = |b: Vec<u8>| String::from_utf8_lossy(&b).into_owned();
        Ok(Ran { code, stdout: text(o), stderr: text(e), seconds: started.elapsed().as_secs_f64() })
    }

    fn store(&self, key: &str, code: i32, ran: &Ran, scratch: &Scratch, share: bool) -> Result<Arc<Outcome>> {
        let mut files = vec![];
        for (_, tag) in OUTPUTS {
            for f in fs::read_dir(scratch.0.join("out").join(tag))?.flatten() {
                if f.file_type()?.is_file() {
                    let digest = blake3::hash(&fs::read(f.path())?).to_hex().to_string();
                    self.objects.take(&f.path(), &digest)?;
                    files.push((tag.to_string(), f.file_name().to_string_lossy().into_owned(), digest));
                }
            }
        }
        let (stdout, stderr) = (ran.stdout.clone(), ran.stderr.clone());
        let outcome = Outcome { code, stdout, stderr, seconds: ran.seconds, files };
        if share {
            let dir = self.result_dir(key);
            fs::create_dir_all(&dir)?;
            let tmp = scratch.0.join("outcome.json");
            fs::write(&tmp, serde_json::to_vec(&outcome)?)?;
            fs::rename(tmp, dir.join("outcome.json"))?;
        }
        Ok(Arc::new(outcome))
    }

    /// Links the outputs into the project.
    fn install(&self, cmd: &Cmd, outcome: &Outcome, outputs: &[(&'static str, String)]) -> Result<()> {
        let _nobody_loads = cmd.workspace.replacing();
        for (tag, to) in outputs {
            let (parent, _) = to.rsplit_once('/').context("output path")?;
            for (_, name, digest) in outcome.files.iter().filter(|(t, ..)| t == tag) {
                let to = format!("{parent}/{name}");
                match cmd.view.place(&to) {
                    Some(Place::Open(root, rel)) => {
                        safefs::link(&root, &rel, &Objects::target(digest)).with_context(|| format!("writing {to}"))?
                    }
                    _ => bail!("cannot write {to}: this package is finished and shared"),
                }
            }
        }
        Ok(())
    }

    /// After a command, if no other runs in this checkout: drops Lake's setup files, which are
    /// large and written anew for each compile, and moves programs to the store.
    pub fn tidy(&self, cmd: &Cmd) -> Result<()> {
        let state = cmd.workspace.lock();
        if !cmd.workspace.alone() {
            return Ok(());
        }
        let root = &cmd.view.host;
        for setup in cmd.done_with.lock().unwrap().drain(..) {
            safefs::remove(root, &setup)?;
        }
        for name in safefs::list(root, ".lake/build/bin") {
            let rel = format!(".lake/build/bin/{name}");
            let Ok(meta) = fs::symlink_metadata(root.join(&rel)) else { continue };
            if meta.is_file() && meta.len() > 1 << 20 && meta.mode() & 0o100 != 0 {
                let digest = self.objects.put(&safefs::read(root, &rel)?)?;
                fs::set_permissions(self.objects.path(&digest), fs::Permissions::from_mode(0o555))?;
                safefs::link(root, &rel, &Objects::target(&digest))?;
            }
        }
        drop(state);
        Ok(())
    }

    /// Forgets the least recently used results beyond the limit, and those nobody used a second
    /// time within two days, such as the ones of every intermediate edit. Then deletes the files
    /// that neither a result nor a checkout needs.
    pub fn clean(&self) -> Result<()> {
        let list = |p: &Path| fs::read_dir(p).into_iter().flatten().flatten().map(|e| e.path()).collect::<Vec<_>>();
        let data = &self.config.data_dir;
        let mut used = HashSet::new();
        for w in list(&data.join("workspaces")) {
            crate::objects::links(&w.join("project/.lake"), &mut used);
        }
        let mut results = vec![];
        for dir in list(&data.join("results")).iter().flat_map(|d| list(d)) {
            let meta = dir.join("outcome.json");
            let Ok(time) = fs::metadata(&meta).and_then(|m| m.modified()) else { continue };
            let Ok(outcome) = serde_json::from_slice::<Outcome>(&fs::read(&meta)?) else { continue };
            results.push((time, dir, outcome));
        }
        results.sort_by_key(|r| std::cmp::Reverse(r.0));
        let mut total = 0;
        for (time, dir, outcome) in results {
            let current = !outcome.files.is_empty() && outcome.files.iter().all(|f| used.contains(&f.2));
            let old = time.elapsed().is_ok_and(|age| age > Duration::from_secs(2 * 86_400));
            let new =
                outcome.files.iter().filter(|f| !used.contains(&f.2)).map(|f| self.objects.size(&f.2)).sum::<u64>();
            if (old && !current && !dir.join("reused").exists()) || total + new > self.config.results_gb << 30 {
                deps::remove_tree(&dir)?;
                continue;
            }
            total += new;
            used.extend(outcome.files.into_iter().map(|f| f.2));
        }
        let freed = self.objects.sweep(&used, Duration::from_secs(86_400))?;
        if freed > 0 {
            eprintln!("deleted {} MB of build files nobody needs", freed >> 20);
        }
        Ok(())
    }

    fn state_dir(&self, cmd: &Cmd, slot: &str) -> PathBuf {
        cmd.workspace.dir.join("state").join(slot)
    }

    /// Links a saved state to `to` if it fits the imports. From then on nobody replaces it.
    fn take_state(&self, cmd: &Cmd, slot: &str, to: &Path, inputs: Option<&BTreeMap<String, String>>) -> bool {
        let dir = self.state_dir(cmd, slot);
        let _held = cmd.workspace.states();
        if !dir.join("imports").is_file() {
            return false;
        }
        if !self.usable(cmd, &dir, inputs) {
            let _ = deps::remove_tree(&dir);
            return false;
        }
        deps::touch(&dir.join("imports"));
        let link = || -> std::io::Result<()> {
            fs::create_dir_all(to)?;
            ["state", "state.deps"].iter().try_for_each(|f| fs::hard_link(dir.join(f), to.join(f)))
        };
        link().is_ok()
    }

    /// Whether everything a saved state was built on is unchanged. A state points into the compiled
    /// files of its imports, so using it with others would be unsound.
    fn usable(&self, cmd: &Cmd, dir: &Path, inputs: Option<&BTreeMap<String, String>>) -> bool {
        let Ok(saved) = fs::read_to_string(dir.join("imports")) else { return false };
        self.state_imports(cmd, dir, inputs).is_some_and(|(now, _)| now == saved)
    }

    /// Digest of the files a saved state refers to, taken from `inputs` or else from the project as
    /// it is now, and the latest change among those that can change.
    fn state_imports(
        &self,
        cmd: &Cmd,
        dir: &Path,
        inputs: Option<&BTreeMap<String, String>>,
    ) -> Option<(String, SystemTime)> {
        let deps: serde_json::Value = serde_json::from_slice(&fs::read(dir.join("state.deps")).ok()?).ok()?;
        let mut files = vec![];
        paths(&deps, &mut files);
        let mut h = blake3::Hasher::new();
        let mut latest = SystemTime::UNIX_EPOCH;
        for f in files.into_iter().filter(|f| !f.starts_with(TOOLCHAIN)) {
            let f = &*moved(f, PROJECT, &cmd.view.root);
            h.update(f.as_bytes());
            let place = cmd.view.place(f)?;
            if let (Some(inputs), Place::Open(_, rel)) = (inputs, &place) {
                h.update(inputs.get(rel)?.as_bytes());
                continue;
            }
            h.update(hex(&self.digest(cmd, f)?).as_bytes());
            if let Place::Open(root, rel) = place {
                // Of the link itself, if it is one: that is what gets replaced.
                let m = fs::symlink_metadata(root.join(rel)).ok()?;
                let changed = SystemTime::UNIX_EPOCH + Duration::new(m.ctime().max(0) as u64, m.ctime_nsec() as u32);
                latest = latest.max(changed);
            }
        }
        Some((h.finalize().to_hex().to_string(), latest))
    }

    /// Saves the state of a file someone is working on, if there are cores to spare for it: the
    /// next run then starts at the first changed line.
    fn save_later(self: &Arc<Self>, cmd: &Arc<Cmd>, plan: Plan, seconds: f64, resumed: bool) {
        let rel = plan.source.strip_prefix(&format!("{}/", cmd.view.root)).unwrap_or("");
        let edited = rel.is_empty() || plan.outputs.is_empty() || cmd.workspace.lock().touched.contains(rel);
        // Loading a state takes about a second; a short run gains nothing.
        let worthwhile = seconds > 2.0;
        let exists = || {
            let _held = cmd.workspace.states();
            self.usable(cmd, &self.state_dir(cmd, &plan.slot), inputs_of(&plan))
        };
        if !cmd.toolchain.saves_state || !edited || !worthwhile || (!resumed && exists()) {
            return;
        }
        let (this, cmd) = (self.clone(), cmd.clone());
        std::thread::spawn(move || {
            if let Err(e) = this.save_state(&cmd, &plan) {
                eprintln!("saving the state of {}: {e:#}", plan.source);
            }
        });
    }

    fn save_state(&self, cmd: &Cmd, plan: &Plan) -> Result<()> {
        let name = format!("state:{}", plan.source);
        let request = Request {
            workspace: cmd.workspace.id.clone(),
            name: name.clone(),
            class: Class::Spare,
            weight: 0.0,
            memory_mb: self.scheduler.expected_mb(&name),
        };
        let asked = Instant::now();
        let stale = || {
            // The file moved on, or nobody had time for this.
            let now = cmd.view.place(&plan.source).and_then(|p| p.read().ok());
            let elsewhere = plan.source.starts_with("/tmp/") || cmd.view.extra.contains_key(&plan.source);
            asked.elapsed() > Duration::from_secs(120) || (!elsewhere && now.as_deref() != Some(&plan.text[..]))
        };
        let Some(permit) = self.scheduler.acquire(request, &stale) else { return Ok(()) };
        let scratch = self.scratch()?;
        let began = SystemTime::now();
        let ran = self.save_run(cmd, plan, &scratch, &permit);
        permit.record(ran.as_ref().is_ok_and(|r| r.code.is_some()));
        drop(permit);
        let dir = scratch.0.join("state");
        if ran?.code.is_none() || !dir.join("state.deps").is_file() {
            return Ok(());
        }
        match self.state_imports(cmd, &dir, inputs_of(plan)) {
            Some((digest, latest)) if latest < began => {
                fs::write(dir.join("imports"), digest)?;
                let to = self.state_dir(cmd, &plan.slot);
                let _held = cmd.workspace.states();
                deps::remove_tree(&to)?;
                fs::create_dir_all(to.parent().unwrap())?;
                fs::rename(&dir, &to)?;
                self.counters.states_saved.fetch_add(1, Ordering::Relaxed);
            }
            _ => {}
        }
        Ok(())
    }

    fn save_run(&self, cmd: &Cmd, plan: &Plan, scratch: &Scratch, permit: &Permit) -> Result<Ran> {
        // Without the outputs: only the state is wanted.
        let mut args = vec![];
        let mut it = plan.args.iter();
        while let Some(a) = it.next() {
            if OUTPUTS.iter().any(|(f, _)| f == a) {
                it.next();
            } else {
                args.push(a.clone());
            }
        }
        args.push(format!("--incr-save={STATE}/state"));
        let plan = Plan { args, ..clone(plan) };
        self.run(cmd, &plan, scratch, None, permit, &|| false)
    }
}

fn clone(p: &Plan) -> Plan {
    Plan {
        module: p.module.clone(),
        source: p.source.clone(),
        text: p.text.clone(),
        args: p.args.clone(),
        outputs: p.outputs.clone(),
        env: p.env.clone(),
        cwd: p.cwd.clone(),
        key: p.key.clone(),
        slot: p.slot.clone(),
        sight: p.sight,
        setup: p.setup.clone(),
        inputs: p.inputs.clone(),
    }
}

struct Ran {
    /// `None` if a signal ended it.
    code: Option<i32>,
    stdout: String,
    stderr: String,
    seconds: f64,
}

/// A directory for one run, deleted afterwards.
pub struct Scratch(pub PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = deps::remove_tree(&self.0);
    }
}

fn slot(cmd: &Cmd, source: &str, args: &[&str], env: &BTreeMap<String, String>, setup: &[u8]) -> String {
    let mut h = blake3::Hasher::new();
    let mut put = |b: &[u8]| {
        h.update(&(b.len() as u64).to_le_bytes());
        h.update(b);
    };
    put(cmd.toolchain.id.as_bytes());
    put(source.as_bytes());
    args.iter().for_each(|a| put(a.as_bytes()));
    for (k, v) in env.iter().filter(|(k, _)| *k != "LEAN_NUM_THREADS") {
        put(k.as_bytes());
        put(v.as_bytes());
    }
    put(setup);
    h.finalize().to_hex()[..32].to_string()
}

/// The frozen imports of a compile. `None` for a plain check, which reads the project's.
fn inputs_of(plan: &Plan) -> Option<&BTreeMap<String, String>> {
    (plan.sight == Sight::Declared).then_some(&plan.inputs)
}

/// The text with paths below `from` changed to paths below `to`.
fn moved(text: &str, from: &str, to: &str) -> String {
    let part = |c: char| c.is_alphanumeric() || "._-/".contains(c);
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(from) {
        let (before, after) = (&rest[..at], &rest[at + from.len()..]);
        let whole = !before.chars().next_back().or(out.chars().next_back()).is_some_and(part)
            && !after.chars().next().is_some_and(|c| c != '/' && part(c));
        out.push_str(before);
        out.push_str(if whole { to } else { from });
        rest = after;
    }
    out + rest
}

fn hex(digest: &Digest) -> String {
    blake3::Hash::from(*digest).to_hex().to_string()
}

fn file_id(m: &fs::Metadata) -> FileId {
    (m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec())
}

fn absolute(cwd: &str, path: &str) -> String {
    let joined = if path.starts_with('/') { path.to_string() } else { format!("{cwd}/{path}") };
    let mut out: Vec<&str> = vec![];
    for part in joined.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            p => out.push(p),
        }
    }
    format!("/{}", out.join("/"))
}

/// All absolute paths in a JSON value, in order.
fn paths<'a>(value: &'a serde_json::Value, out: &mut Vec<&'a str>) {
    match value {
        serde_json::Value::String(s) if s.starts_with('/') => out.push(s),
        serde_json::Value::Array(a) => a.iter().for_each(|v| paths(v, out)),
        serde_json::Value::Object(o) => o.values().for_each(|v| paths(v, out)),
        _ => {}
    }
}

/// Whether a child has ended, leaving it to be reaped so that its number stays taken.
fn exited(pid: u32) -> bool {
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        libc::waitid(libc::P_PID, pid, &mut info, flags) == 0 && info.si_pid() != 0
    }
}

fn hung_up(stream: &UnixStream) -> bool {
    let mut p = libc::pollfd { fd: stream.as_raw_fd(), events: libc::POLLRDHUP, revents: 0 };
    unsafe { libc::poll(&mut p, 1, 0) > 0 && p.revents & (libc::POLLRDHUP | libc::POLLHUP | libc::POLLERR) != 0 }
}

fn peer(stream: &UnixStream) -> Option<u32> {
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let ok = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut _ as *mut _,
            &mut len,
        )
    };
    (ok == 0 && cred.pid > 0).then_some(cred.pid as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn which_files_may_read_others() {
        assert!(reads_files("def x := include_str \"a.txt\""));
        assert!(reads_files("#eval IO.FS.readFile \"a\""));
        assert!(!reads_files("def main : IO Unit := IO.println \"hi\"\n#eval 1 + 1"));
    }

    #[test]
    fn paths_move_only_as_a_whole() {
        assert_eq!(moved("/a/b.lean:1 '/a' /a:/a/c", "/a", "/lean/p"), "/lean/p/b.lean:1 '/lean/p' /lean/p:/lean/p/c");
        assert_eq!(moved("/x/a/b /ab /a-b", "/a", "/p"), "/x/a/b /ab /a-b");
    }

    #[test]
    fn paths_are_normalised() {
        assert_eq!(absolute("/a/b", "../c/./d.lean"), "/a/c/d.lean");
        assert_eq!(absolute("/a", "/x//y"), "/x/y");
    }
}
