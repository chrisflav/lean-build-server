//! Decides when each `lean` may run.
//!
//! One budget of processors and memory covers all workspaces. Checks an agent waits for go before
//! builds; among builds the workspace with the least running goes first, and within a workspace
//! the module with the most work behind it.

use crate::sandbox::memory_mb;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Class {
    /// Someone waits for this one file.
    Check,
    Build,
    /// Worth doing only on cores that would be idle; stopped as soon as they are not.
    Spare,
}

#[derive(Clone, Debug)]
pub struct Request {
    pub workspace: String,
    pub name: String,
    pub class: Class,
    /// Expected seconds until everything waiting for this module is done.
    pub weight: f64,
    pub memory_mb: u64,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Past {
    /// The last peaks, newest last.
    peaks: Vec<u64>,
    pub seconds: f64,
}

struct Waiting {
    id: u64,
    since: Instant,
    request: Request,
}

struct Running {
    request: Request,
    started: Instant,
    pid: Option<u32>,
    now_mb: u64,
    peak_mb: u64,
    evicted: Arc<Evicted>,
    /// How many requests below this job wait or run. Meanwhile it only waits for them, and its
    /// place is theirs.
    lent: usize,
}

/// Whether a job was stopped, and whether it was too large even alone.
#[derive(Default)]
pub struct Evicted {
    stopped: AtomicBool,
    alone: AtomicBool,
}

#[derive(Default)]
struct State {
    waiting: Vec<Waiting>,
    running: HashMap<u64, Running>,
    history: HashMap<String, Past>,
    dirty: bool,
}

pub struct Scheduler {
    cores: usize,
    memory_mb: u64,
    /// The limit for a job that runs alone.
    alone_mb: u64,
    default_mb: u64,
    file: PathBuf,
    state: Mutex<State>,
    turn: Condvar,
    next: AtomicU64,
}

/// The right to run; giving it up starts the next job.
pub struct Permit {
    scheduler: Arc<Scheduler>,
    id: u64,
    pub threads: usize,
    evicted: Arc<Evicted>,
}

pub struct Lent {
    scheduler: Arc<Scheduler>,
    ids: Vec<u64>,
}

impl Drop for Lent {
    fn drop(&mut self) {
        let mut state = self.scheduler.state.lock().unwrap();
        for id in &self.ids {
            if let Some(r) = state.running.get_mut(id) {
                r.lent -= 1;
            }
        }
    }
}

/// A job that has waited this long is not overtaken by smaller ones any more.
const PATIENCE: Duration = Duration::from_secs(20);

impl Scheduler {
    pub fn new(cores: usize, memory_mb: u64, alone_mb: u64, default_mb: u64, file: PathBuf) -> Arc<Scheduler> {
        let history = std::fs::read(&file).ok().and_then(|d| serde_json::from_slice(&d).ok()).unwrap_or_default();
        let s = Arc::new(Scheduler {
            cores,
            memory_mb,
            alone_mb: alone_mb.max(memory_mb),
            default_mb,
            file,
            state: Mutex::new(State { history, ..State::default() }),
            turn: Condvar::new(),
            next: AtomicU64::new(0),
        });
        let watcher = Arc::downgrade(&s);
        std::thread::spawn(move || {
            let mut round = 0u64;
            while let Some(s) = watcher.upgrade() {
                s.watch();
                round += 1;
                if round.is_multiple_of(240) {
                    s.save();
                }
                drop(s);
                std::thread::sleep(Duration::from_millis(250));
            }
        });
        s
    }

    pub fn past(&self, name: &str) -> Option<Past> {
        self.state.lock().unwrap().history.get(name).cloned()
    }

    pub fn expected_mb(&self, name: &str) -> u64 {
        self.past(name).and_then(|p| p.peaks.iter().max().copied()).unwrap_or(self.default_mb)
    }

    /// Waits for a turn. `None` if `cancelled` became true first.
    pub fn acquire(self: &Arc<Self>, request: Request, cancelled: &dyn Fn() -> bool) -> Option<Permit> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let mut state = self.state.lock().unwrap();
        state.waiting.push(Waiting { id, since: Instant::now(), request });
        loop {
            if cancelled() {
                state.waiting.retain(|w| w.id != id);
                self.turn.notify_all();
                return None;
            }
            if self.choose(&state) == Some(id) {
                let at = state.waiting.iter().position(|w| w.id == id).unwrap();
                let request = state.waiting.swap_remove(at).request;
                let free = self.cores.saturating_sub(state.running.values().filter(|r| r.lent == 0).count() + 1);
                // Lean checks the proofs of one file in parallel, so idle cores are worth lending.
                let threads = (1 + free / (state.waiting.len() + 1)).clamp(1, 8);
                let evicted = Arc::new(Evicted::default());
                state.running.insert(
                    id,
                    Running {
                        request,
                        started: Instant::now(),
                        pid: None,
                        now_mb: 0,
                        peak_mb: 0,
                        evicted: evicted.clone(),
                        lent: 0,
                    },
                );
                self.turn.notify_all();
                return Some(Permit { scheduler: self.clone(), id, threads, evicted });
            }
            if state.waiting.iter().any(|w| w.id == id && w.request.class != Class::Spare) {
                Self::make_room(&state);
            }
            state = self.turn.wait_timeout(state, Duration::from_millis(250)).unwrap().0;
        }
    }

    /// To be held while a request of one of these processes, or of a child of theirs, is served.
    /// A `lean --run` that calls `lake build` would otherwise wait for its own place.
    pub fn lend(self: &Arc<Self>, pids: &[u32]) -> Lent {
        let mut state = self.state.lock().unwrap();
        let holders = state.running.iter_mut().filter(|(_, r)| r.pid.is_some_and(|p| pids.contains(&p)));
        let ids = holders.map(|(id, r)| {
            r.lent += 1;
            *id
        });
        let ids = ids.collect();
        self.turn.notify_all();
        Lent { scheduler: self.clone(), ids }
    }

    /// Stops the spare jobs because another job waits.
    fn make_room(state: &State) {
        for r in state.running.values().filter(|r| r.request.class == Class::Spare) {
            if let Some(pid) = r.pid {
                if !r.evicted.stopped.swap(true, Ordering::SeqCst) {
                    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
                }
            }
        }
    }

    /// The job whose turn it is, if there is room for it.
    fn choose(&self, state: &State) -> Option<u64> {
        let active = || state.running.values().filter(|r| r.lent == 0);
        let busy = active().count();
        let interactive_running = active().filter(|r| r.request.class == Class::Check).count();
        let used: u64 = state.running.values().map(|r| r.request.memory_mb.max(r.now_mb)).sum();
        let mut load: HashMap<&str, usize> = HashMap::new();
        for r in active() {
            *load.entry(r.request.workspace.as_str()).or_default() += 1;
        }
        let mut order: Vec<&Waiting> = state.waiting.iter().collect();
        order.sort_by(|a, b| {
            let key = |w: &Waiting| (w.request.class, load.get(w.request.workspace.as_str()).copied().unwrap_or(0));
            key(a).cmp(&key(b)).then(b.request.weight.total_cmp(&a.request.weight)).then(a.id.cmp(&b.id))
        });
        for w in order {
            // Two extra places keep short checks from waiting behind a full house of builds.
            let places =
                if w.request.class == Class::Check && interactive_running < 2 { self.cores + 2 } else { self.cores };
            if w.request.class == Class::Spare && busy + 1 >= self.cores.max(2) {
                return None;
            }
            let fits = used + w.request.memory_mb <= self.memory_mb || busy == 0;
            if busy < places && fits {
                return Some(w.id);
            }
            if busy < places && w.since.elapsed() > PATIENCE {
                return None;
            }
        }
        None
    }

    /// Measures the running jobs, and stops the youngest if together they exceed the budget. A
    /// job that runs alone has a larger one, or some files could never be compiled.
    fn watch(&self) {
        let pids: Vec<(u64, u32)> = {
            let state = self.state.lock().unwrap();
            state.running.iter().filter_map(|(id, r)| Some((*id, r.pid?))).collect()
        };
        let measured: Vec<(u64, u64)> = pids.into_iter().map(|(id, pid)| (id, memory_mb(pid))).collect();
        let mut state = self.state.lock().unwrap();
        let mut total = 0;
        for (id, mb) in measured {
            if let Some(r) = state.running.get_mut(&id) {
                r.now_mb = mb;
                r.peak_mb = r.peak_mb.max(mb);
                total += mb;
            }
        }
        // One without a process yet uses nothing, and could not be stopped in the place of the other.
        let alone = state.running.values().filter(|r| r.lent == 0 && r.pid.is_some()).count() <= 1;
        if total > if alone { self.alone_mb } else { self.memory_mb } {
            // Builds are repeated, a check would have to be repeated by whoever asked for it.
            let youngest = state
                .running
                .values()
                .filter(|r| r.pid.is_some())
                .max_by_key(|r| (r.lent == 0, r.request.class, r.started));
            if let Some(r) = youngest {
                if !r.evicted.stopped.swap(true, Ordering::SeqCst) {
                    // Others that lent their place count towards the total.
                    r.evicted.alone.store(alone && state.running.len() == 1, Ordering::SeqCst);
                    let pid = r.pid.unwrap();
                    eprintln!("over budget at {total} MB: stopping {} at {} MB", r.request.name, r.now_mb);
                    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
                }
            }
        }
    }

    pub fn save(&self) {
        let data = {
            let mut state = self.state.lock().unwrap();
            if !std::mem::take(&mut state.dirty) {
                return;
            }
            serde_json::to_vec(&state.history)
        };
        let tmp = self.file.with_extension("tmp");
        if let Ok(data) = data {
            let _ = std::fs::write(&tmp, data).and_then(|_| std::fs::rename(&tmp, &self.file));
        }
    }

    pub fn describe(&self) -> serde_json::Value {
        let state = self.state.lock().unwrap();
        let running: Vec<_> = state
            .running
            .values()
            .map(|r| {
                serde_json::json!({
                    "name": r.request.name, "workspace": r.request.workspace,
                    "seconds": r.started.elapsed().as_secs(), "memory_mb": r.now_mb,
                })
            })
            .collect();
        serde_json::json!({
            "cores": self.cores, "memory_mb": self.memory_mb,
            "running": running, "waiting": state.waiting.len(),
        })
    }
}

impl Permit {
    pub fn watch(&self, pid: u32) {
        if let Some(r) = self.scheduler.state.lock().unwrap().running.get_mut(&self.id) {
            r.pid = Some(pid);
        }
    }

    /// To be called before the process is reaped, when its number may be used again.
    pub fn unwatch(&self) {
        if let Some(r) = self.scheduler.state.lock().unwrap().running.get_mut(&self.id) {
            r.pid = None;
        }
    }

    pub fn was_evicted(&self) -> bool {
        self.evicted.stopped.load(Ordering::SeqCst)
    }

    /// Whether it was stopped although no other job ran, so that another attempt is of no use.
    pub fn is_too_large(&self) -> bool {
        self.evicted.alone.load(Ordering::SeqCst)
    }

    /// Records what the job needed. `whole` is false if part of its work was skipped.
    pub fn record(&self, whole: bool) {
        let mut state = self.scheduler.state.lock().unwrap();
        let Some(r) = state.running.get(&self.id) else { return };
        let (name, seconds) = (r.request.name.clone(), r.started.elapsed().as_secs_f64());
        // An evicted job would have grown further, one that had just begun by much more.
        let peak = if self.was_evicted() { (r.peak_mb * 3 / 2).max(self.scheduler.default_mb) } else { r.peak_mb };
        let past = state.history.entry(name).or_default();
        if peak > 0 && (whole || self.was_evicted()) {
            past.peaks.push(peak + peak / 10);
            if past.peaks.len() > 4 {
                past.peaks.remove(0);
            }
        }
        if whole {
            past.seconds = if past.seconds == 0.0 { seconds } else { 0.5 * (past.seconds + seconds) };
        }
        state.dirty = true;
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.scheduler.state.lock().unwrap().running.remove(&self.id);
        self.scheduler.turn.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(workspace: &str, weight: f64, memory_mb: u64, check: bool) -> Request {
        let class = if check { Class::Check } else { Class::Build };
        Request { workspace: workspace.into(), name: format!("{workspace}{weight}"), class, weight, memory_mb }
    }

    fn scheduler(cores: usize) -> Arc<Scheduler> {
        Scheduler::new(cores, 1000, 1000, 100, PathBuf::from("/nonexistent/history"))
    }

    #[test]
    fn a_job_lends_its_place_to_what_it_waits_for() {
        let s = scheduler(1);
        let outer = s.acquire(request("a", 1.0, 100, false), &|| false).unwrap();
        outer.watch(4_000_000);
        let start = Instant::now();
        let late = || start.elapsed() > Duration::from_millis(300);
        assert!(s.acquire(request("a", 2.0, 100, false), &late).is_none());
        let lent = s.lend(&[7, 4_000_000]);
        let inner = s.acquire(request("a", 2.0, 100, false), &|| false).unwrap();
        drop((inner, lent));
        let start = Instant::now();
        assert!(s.acquire(request("a", 2.0, 100, false), &|| start.elapsed() > Duration::from_millis(300)).is_none());
        outer.unwatch();
    }

    /// Queues the requests behind a running job and returns the order in which they ran.
    fn order(first: Request, rest: Vec<Request>) -> Vec<String> {
        let s = scheduler(1);
        let held = s.acquire(first, &|| false).unwrap();
        let ran = Arc::new(Mutex::new(vec![]));
        let threads: Vec<_> = rest
            .into_iter()
            .map(|r| {
                let (s, ran) = (s.clone(), ran.clone());
                std::thread::sleep(Duration::from_millis(5));
                std::thread::spawn(move || {
                    let name = r.name.clone();
                    let _p = s.acquire(r, &|| false).unwrap();
                    ran.lock().unwrap().push(name);
                })
            })
            .collect();
        std::thread::sleep(Duration::from_millis(50));
        drop(held);
        threads.into_iter().for_each(|t| t.join().unwrap());
        let ran = ran.lock().unwrap().clone();
        ran
    }

    #[test]
    fn longest_path_first() {
        let rest = vec![request("a", 1.0, 1, false), request("a", 9.0, 1, false), request("a", 5.0, 1, false)];
        assert_eq!(order(request("b", 0.0, 1, false), rest), ["a9", "a5", "a1"]);
    }

    #[test]
    fn a_workspace_without_running_jobs_goes_first() {
        let s = scheduler(2);
        let _held = s.acquire(request("a", 0.0, 1, false), &|| false).unwrap();
        let mut state = State::default();
        std::mem::swap(&mut state.running, &mut s.state.lock().unwrap().running);
        for (id, r) in [(7, request("a", 9.0, 1, false)), (8, request("b", 1.0, 1, false))] {
            state.waiting.push(Waiting { id, since: Instant::now(), request: r });
        }
        assert_eq!(s.choose(&state), Some(8));
        state.waiting.push(Waiting { id: 9, since: Instant::now(), request: request("a", 0.0, 1, true) });
        assert_eq!(s.choose(&state), Some(9));
    }

    #[test]
    fn memory_is_a_limit_but_never_a_deadlock() {
        let s = scheduler(4);
        let big = s.acquire(request("a", 0.0, 5000, false), &|| false).unwrap();
        let gone = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let waits = scope.spawn(|| s.acquire(request("a", 0.0, 1, false), &|| gone.load(Ordering::SeqCst)));
            std::thread::sleep(Duration::from_millis(50));
            gone.store(true, Ordering::SeqCst);
            assert!(waits.join().unwrap().is_none());
        });
        drop(big);
        assert!(s.acquire(request("a", 0.0, 1, false), &|| false).is_some());
    }

    #[test]
    fn a_job_that_has_not_begun_costs_nobody_the_place() {
        let s = Scheduler::new(4, 300, 1000, 50, PathBuf::from("/nonexistent/history"));
        let large = s.acquire(request("a", 9.0, 50, true), &|| false).unwrap();
        let young = s.acquire(request("a", 1.0, 50, false), &|| false).unwrap();
        // `tail` holds a line until it is whole.
        let script = "(head -c 400000000 /dev/zero; sleep 2) | tail -n 1 > /dev/null";
        let mut child = std::process::Command::new("sh").args(["-c", script]).spawn().unwrap();
        large.watch(child.id());
        let until = Instant::now() + Duration::from_secs(10);
        while s.state.lock().unwrap().running[&large.id].peak_mb < 350 {
            assert!(Instant::now() < until && child.try_wait().unwrap().is_none(), "it never grew");
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(600));
        assert!(!large.was_evicted());
        child.wait().unwrap();
        large.unwatch();
        drop(young);
    }
}
