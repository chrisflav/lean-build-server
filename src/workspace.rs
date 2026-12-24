//! The server's copy of one checkout.

use crate::deps::{copy_tree, remove_tree, Package};
use crate::objects::Objects;
use crate::safefs;
use crate::wire::{self, Change, Entry, Tree};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::ErrorKind;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

pub struct Workspace {
    pub id: String,
    pub dir: PathBuf,
    state: Mutex<State>,
    /// Commands under way.
    active: AtomicUsize,
    /// When the client looked at the files that are here now, by its clock.
    scanned: Mutex<u64>,
    /// Held to replace or take a saved state.
    states: Mutex<()>,
    /// Held while a client is told of changes, so that each change starts from what the one before
    /// left in the checkout.
    reporting: Mutex<()>,
}

/// Counts a command for as long as it runs.
pub struct Active(Arc<Workspace>);

impl Drop for Active {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct State {
    /// What the client has, as far as known, and what is therefore on disk.
    pub tree: Tree,
    stamps: BTreeMap<String, Stamp>,
    /// Files changed since the first command: the ones being worked on.
    pub touched: BTreeSet<String>,
    synced: bool,
    /// Dependencies checked out here, by name.
    packages: BTreeMap<String, String>,
    /// Versions of files that were sent and not confirmed. The checkout may have any of them.
    #[serde(skip)]
    sent: BTreeMap<String, Vec<Version>>,
}

/// What a path was, if anything, and the stamp of the file.
type Version = (Option<Entry>, Option<Stamp>);

type Stamp = (u64, i64, i64, u64);

fn stamp(m: &fs::Metadata) -> Stamp {
    (m.len(), m.mtime(), m.mtime_nsec(), m.ino())
}

impl State {
    fn note(&mut self, path: String, (entry, stamp): Version) {
        match stamp {
            Some(s) => self.stamps.insert(path.clone(), s),
            None => self.stamps.remove(&path),
        };
        match entry {
            Some(entry) => self.tree.insert(path, entry),
            None => self.tree.remove(&path),
        };
    }

    fn version_sent(&self, path: &str, entry: Option<&Entry>) -> Option<Version> {
        self.sent.get(path)?.iter().rev().find(|v| v.0.as_ref() == entry).cloned()
    }

    /// A change that is about to be sent.
    fn found(
        &mut self,
        path: String,
        before: Option<Entry>,
        after: Option<Entry>,
        data: Vec<u8>,
        stamp: Option<Stamp>,
    ) -> Found {
        let versions = self.sent.entry(path.clone()).or_default();
        let sent = versions.iter().map(|v| v.0.clone()).collect();
        versions.push((after.clone(), stamp));
        Found { change: Change { path, before, sent, after, size: data.len() as u64 }, data, stamp }
    }
}

impl Workspace {
    pub fn open(dir: PathBuf, id: String) -> Result<Workspace> {
        fs::create_dir_all(dir.join("project"))?;
        fs::create_dir_all(dir.join("state"))?;
        let state = fs::read(dir.join("state.json")).ok().and_then(|d| serde_json::from_slice(&d).ok());
        let state = state.unwrap_or_default();
        Ok(Workspace {
            id,
            dir,
            state: Mutex::new(state),
            active: AtomicUsize::new(0),
            scanned: Mutex::default(),
            states: Mutex::default(),
            reporting: Mutex::default(),
        })
    }

    pub fn project(&self) -> PathBuf {
        self.dir.join("project")
    }

    /// Whether no more than one command runs here. Commands start with the lock held.
    pub fn alone(&self) -> bool {
        self.active.load(Ordering::SeqCst) <= 1
    }

    pub fn reporting(&self) -> MutexGuard<'_, ()> {
        self.reporting.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Digest of the project's files, to notice changes.
    pub fn digest(&self) -> String {
        wire::tree_digest(&self.lock().tree)
    }

    pub fn states(&self) -> MutexGuard<'_, ()> {
        self.states.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Starts a command. If a command before it was killed, what that one changed is forgotten here,
    /// as its client never heard of it.
    ///
    /// Two commands in one checkout may arrive in another order than they looked at the files. The
    /// older look then has to be taken again, or it would undo edits under the newer command. The same
    /// goes for a look from before files were delivered.
    pub fn begin(self: &Arc<Self>, state: &mut State, scanned: u64) -> Result<Active> {
        let others = self.active.fetch_add(1, Ordering::SeqCst);
        let active = Active(self.clone());
        let mut last = self.scanned.lock().unwrap();
        if others > 0 && scanned < *last {
            bail!(wire::CHANGED);
        }
        *last = scanned;
        if others > 0 {
            return Ok(active);
        }
        // A command may have put links here, which must not lead the server elsewhere.
        safefs::directory(&self.project(), ".lake/packages")?;
        state.sent.clear();
        let mut seen = BTreeSet::new();
        prune(state, &self.project(), "", &mut seen)?;
        state.tree.retain(|p, _| seen.contains(p));
        state.stamps.retain(|p, _| seen.contains(p));
        Ok(active)
    }

    fn save(&self, state: &State) -> Result<()> {
        let tmp = self.dir.join("state.tmp");
        fs::write(&tmp, serde_json::to_vec(state)?)?;
        Ok(fs::rename(tmp, self.dir.join("state.json"))?)
    }

    /// Makes the copy match `tree`. `fetch` is asked for the contents not known yet and puts them
    /// among the blobs.
    pub fn sync(
        &self,
        state: &mut State,
        tree: Tree,
        blobs: &Blobs,
        fetch: &mut dyn FnMut(Vec<String>) -> Result<()>,
    ) -> Result<()> {
        for (path, entry) in &tree {
            let parts = wire::relative_parts(path)?;
            if parts.iter().any(|p| matches!(*p, ".lake" | ".git")) {
                bail!("unexpected path {path:?}");
            }
            if let Entry::File { hash, .. } = entry {
                Blobs::check(hash)?;
            }
        }
        let changed: Vec<(&String, &Entry)> = tree.iter().filter(|(p, e)| state.tree.get(*p) != Some(e)).collect();
        let missing: BTreeSet<String> = changed
            .iter()
            .filter_map(|(_, e)| match e {
                Entry::File { hash, .. } if !blobs.has(hash) => Some(hash.clone()),
                _ => None,
            })
            .collect();
        fetch(missing.into_iter().collect())?;
        let root = self.project();
        let gone: Vec<String> = state.tree.keys().filter(|p| !tree.contains_key(*p)).cloned().collect();
        // Until everything is written, the state on disk is that of no tree.
        let first = !std::mem::replace(&mut state.synced, true);
        for path in gone {
            // Gone because the client was told so. By now there may be a new file.
            if state.version_sent(&path, None).is_some() {
                state.note(path, (None, None));
                continue;
            }
            // Whatever was sent is outdated by what the user did since.
            state.sent.remove(&path);
            safefs::remove(&root, &path)?;
            // Without the directories that became empty by this.
            let above = path.match_indices('/').map(|(i, _)| &path[..i]).collect::<Vec<_>>();
            for dir in above.into_iter().rev().filter(|d| !tree.contains_key(*d)) {
                if !safefs::remove_directory(&root, dir) {
                    break;
                }
            }
            state.tree.remove(&path);
            state.stamps.remove(&path);
        }
        for (path, entry) in changed {
            // The client has it from here. Its writer may have gone on since.
            if let Some(version) = state.version_sent(path, Some(entry)) {
                state.note(path.clone(), version);
                continue;
            }
            // Whatever was sent is outdated here too, and so is what was sent for the paths above.
            for (i, _) in path.match_indices('/') {
                state.sent.remove(&path[..i]);
            }
            state.sent.remove(path);
            state.tree.remove(path);
            let meta = match entry {
                Entry::File { hash, exec } => {
                    let data = blobs.get(hash)?;
                    // Taken first, so that what is written after the comparison is noticed.
                    let old = fs::symlink_metadata(root.join(path));
                    let old = old.ok().filter(|m| (m.permissions().mode() & 0o100 != 0) == *exec);
                    match old.filter(|_| safefs::read(&root, path).is_ok_and(|d| d == data)) {
                        // A command may have it open and go on writing.
                        Some(meta) => meta,
                        None => safefs::write(&root, path, &data, *exec)?,
                    }
                }
                Entry::Dir => {
                    safefs::directory(&root, path)?;
                    state.tree.insert(path.clone(), Entry::Dir);
                    continue;
                }
                Entry::Link { target } => {
                    safefs::link(&root, path, target)?;
                    fs::symlink_metadata(root.join(path))?
                }
            };
            if !first {
                state.touched.insert(path.clone());
            }
            state.stamps.insert(path.clone(), stamp(&meta));
            state.tree.insert(path.clone(), entry.clone());
        }
        self.save(state)
    }

    /// The files and empty directories that are not as noted, and the ones that are gone.
    #[allow(clippy::type_complexity)]
    fn look(&self, state: &State, projectless: bool) -> Result<(Vec<(String, fs::Metadata)>, Vec<String>)> {
        let mut seen = BTreeSet::new();
        let mut new = vec![];
        let mut todo = vec![(self.project(), String::new())];
        while let Some((dir, prefix)) = todo.pop() {
            let items = match safefs::entries(&dir) {
                // Commands may still be running.
                Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => continue,
                items => items?,
            };
            if let (true, Some(rel)) = (items.is_empty(), prefix.strip_suffix('/')) {
                let Ok(meta) = fs::symlink_metadata(&dir) else { continue };
                if state.tree.get(rel) != Some(&Entry::Dir) {
                    new.push((rel.to_string(), meta));
                }
                seen.insert(rel.to_string());
            }
            for item in items {
                let Some(name) = item.file_name().to_str().map(String::from) else { continue };
                let skip = name == ".lake" || (name == ".git" && !projectless) || name.starts_with(".lbs-tmp-");
                let Ok(meta) = item.metadata() else { continue };
                if skip || in_store(&item.path(), &meta) {
                    continue;
                }
                let rel = format!("{prefix}{name}");
                if meta.is_dir() {
                    todo.push((item.path(), rel + "/"));
                    continue;
                }
                if state.stamps.get(&rel) != Some(&stamp(&meta)) {
                    new.push((rel.clone(), meta));
                }
                seen.insert(rel);
            }
        }
        let gone = state.tree.keys().filter(|p| !seen.contains(*p)).cloned().collect();
        Ok((new, gone))
    }

    /// Whether the files are the noted ones, not counting `except`.
    pub fn unchanged(&self, projectless: bool, except: Option<&str>) -> Result<bool> {
        let (new, gone) = self.look(&self.lock(), projectless)?;
        Ok(new.iter().map(|n| &n.0).chain(&gone).all(|p| Some(p.as_str()) == except))
    }

    /// Finds the project files that commands changed and no client is known to have. They stay
    /// noted as they were until `delivered`: if this client goes away, another one is told.
    pub fn changes(&self, projectless: bool) -> Result<Vec<Found>> {
        let mut state = self.lock();
        let root = self.project();
        let mut out = vec![];
        let (new, gone) = self.look(&state, projectless)?;
        for (path, meta) in new {
            let (after, data) = if meta.is_dir() {
                (Entry::Dir, vec![])
            } else if meta.is_symlink() {
                let Ok(target) = fs::read_link(root.join(&path)) else { continue };
                (Entry::Link { target: target.to_string_lossy().into_owned() }, vec![])
            } else if meta.is_file() {
                let Ok(data) = safefs::read(&root, &path) else { continue };
                let exec = meta.permissions().mode() & 0o100 != 0;
                (Entry::File { hash: blake3::hash(&data).to_hex().to_string(), exec }, data)
            } else {
                continue;
            };
            let before = state.tree.get(&path).cloned();
            let stamp = (!meta.is_dir()).then(|| stamp(&meta));
            if before.as_ref() == Some(&after) {
                state.stamps.extend(stamp.map(|s| (path, s)));
                continue;
            }
            out.push(state.found(path, before, Some(after), data, stamp));
        }
        let mut dirs = BTreeSet::new();
        for path in gone {
            let above = path.match_indices('/').map(|(i, _)| path[..i].to_string());
            dirs.extend(above.filter(|d| !safefs::is_directory(&root, d)));
            let before = state.tree.get(&path).cloned();
            out.push(state.found(path, before, None, vec![], None));
        }
        for path in dirs {
            out.push(state.found(path, Some(Entry::Dir), None, vec![], None));
        }
        // Deletions first, as a directory may have taken the place of a file, and from the inside out.
        out.sort_by_key(|f| {
            let c = &f.change;
            (c.after.is_some(), c.before == Some(Entry::Dir), std::cmp::Reverse(c.path.len()))
        });
        Ok(out)
    }

    /// Notes changes that a client has, and since when by its clock.
    pub fn delivered(&self, found: Vec<Found>, time: u64) -> Result<()> {
        let mut state = self.lock();
        let mut last = self.scanned.lock().unwrap();
        *last = time.max(*last);
        // The user may have changed some again, and a later command brought that. A path can occur
        // twice, as a directory that went and a file that came.
        let current = found.iter().filter_map(|f| Some(state.sent.remove_entry(&f.change.path)?.0));
        let current: BTreeSet<String> = current.collect();
        for Found { change, stamp, .. } in found {
            if !current.contains(&change.path) {
                continue;
            }
            state.note(change.path, (change.after, stamp));
        }
        self.save(&state)
    }

    /// Checks out the dependencies that are not mounted, and drops the ones no longer used.
    pub fn install(
        &self,
        state: &mut State,
        wanted: &[(Package, PathBuf)],
        mounted: &BTreeMap<String, PathBuf>,
    ) -> Result<()> {
        let opened = safefs::directory(&self.project(), ".lake/packages")?;
        // Of this process by number, as `cp` uses it too.
        let into = PathBuf::from(format!("/proc/{}/fd/{}", std::process::id(), opened.as_raw_fd()));
        for (p, source) in wanted {
            let to = into.join(&p.name);
            if state.packages.get(&p.name) == Some(&p.rev) && to.join(".git").is_dir() {
                continue;
            }
            state.packages.remove(&p.name);
            clear(&to)?;
            copy_tree(source, &to).with_context(|| format!("installing {}", p.name))?;
            state.packages.insert(p.name.clone(), p.rev.clone());
        }
        for name in mounted.keys() {
            // An empty directory to mount on.
            let to = into.join(name);
            let empty = to.is_dir() && fs::read_dir(&to)?.next().is_none();
            if !empty || fs::symlink_metadata(&to)?.is_symlink() {
                clear(&to)?;
                fs::create_dir(&to)?;
            }
            state.packages.remove(name);
        }
        self.save(state)
    }
}

/// A change to a project file, with the new contents.
pub struct Found {
    pub change: Change,
    pub data: Vec<u8>,
    stamp: Option<Stamp>,
}

/// Whether this is a build file: a link that means nothing in the pod.
fn in_store(path: &Path, meta: &fs::Metadata) -> bool {
    meta.is_symlink() && fs::read_link(path).is_ok_and(|t| Objects::linked(&t).is_some())
}

/// Deletes what is not noted as the client's, except build files, and collects the rest. Tells
/// whether the directory is empty now.
fn prune(state: &State, dir: &Path, prefix: &str, seen: &mut BTreeSet<String>) -> Result<bool> {
    let mut empty = true;
    for item in safefs::entries(dir)? {
        let rel = item.file_name().to_str().map(|name| format!("{prefix}{name}"));
        let Some(rel) = rel.filter(|r| r != ".lake") else {
            empty = false;
            continue;
        };
        let meta = item.metadata()?;
        if meta.is_dir() {
            if !prune(state, &item.path(), &format!("{rel}/"), seen)? {
                empty = false;
            } else if state.tree.get(&rel) == Some(&Entry::Dir) {
                empty = false;
                seen.insert(rel);
            } else {
                fs::remove_dir(item.path())?;
            }
        } else if state.tree.contains_key(&rel) && state.stamps.get(&rel) == Some(&stamp(&meta)) {
            empty = false;
            seen.insert(rel);
        } else if in_store(&item.path(), &meta) {
            empty = false;
        } else {
            fs::remove_file(item.path())?;
        }
    }
    Ok(empty)
}

fn clear(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => remove_tree(path),
        Ok(_) => Ok(fs::remove_file(path)?),
        Err(_) => Ok(()),
    }
}

/// File contents by hash, shared by all workspaces.
pub struct Blobs {
    pub dir: PathBuf,
}

impl Blobs {
    pub fn check(hash: &str) -> Result<()> {
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("bad hash {hash:?}");
        }
        Ok(())
    }

    fn path(&self, hash: &str) -> PathBuf {
        self.dir.join(&hash[..2]).join(&hash[2..])
    }

    pub fn has(&self, hash: &str) -> bool {
        self.path(hash).is_file()
    }

    pub fn get(&self, hash: &str) -> Result<Vec<u8>> {
        let path = self.path(hash);
        crate::deps::touch(&path);
        let data = fs::read(&path).map_err(|_| anyhow::anyhow!(wire::CHANGED))?;
        if blake3::hash(&data).to_hex().as_str() != hash {
            // A crash of the machine may leave this. It is asked for again.
            fs::remove_file(&path)?;
            bail!(wire::CHANGED);
        }
        Ok(data)
    }

    pub fn put(&self, data: &[u8]) -> Result<()> {
        let path = self.path(&blake3::hash(data).to_hex());
        fs::create_dir_all(path.parent().unwrap())?;
        let tmp = self.dir.join(format!("tmp-{:?}", std::thread::current().id()).replace(['(', ')'], ""));
        fs::write(&tmp, data)?;
        Ok(fs::rename(tmp, path)?)
    }
}

/// How much work waits for each module: its own expected time plus that of the slowest chain of
/// modules importing it.
pub fn weights(files: &HashMap<String, (Vec<String>, f64)>) -> HashMap<String, f64> {
    let mut importers: HashMap<&str, Vec<&str>> = HashMap::new();
    for (module, (imports, _)) in files {
        for i in imports.iter().filter(|i| files.contains_key(*i)) {
            importers.entry(i).or_default().push(module);
        }
    }
    let mut done: HashMap<String, f64> = HashMap::new();
    for start in files.keys() {
        // Depth first without recursion; a cycle, which Lake will report, counts as no work.
        let mut stack = vec![(start.as_str(), false)];
        let mut open = BTreeSet::new();
        while let Some((m, ready)) = stack.pop() {
            if done.contains_key(m) {
                continue;
            }
            let next = importers.get(m).map(Vec::as_slice).unwrap_or(&[]);
            if ready || next.is_empty() {
                let behind = next.iter().filter_map(|n| done.get(*n)).copied().fold(0.0, f64::max);
                done.insert(m.to_string(), files[m].1 + behind);
            } else if open.insert(m) {
                stack.push((m, true));
                stack.extend(next.iter().map(|n| (*n, false)));
            }
        }
    }
    done
}

/// The words of each line of a file's header.
pub fn header(text: &str) -> Vec<Vec<&str>> {
    let mut out = vec![];
    let mut comment = 0;
    for line in text.lines() {
        let line = line.trim();
        if comment > 0 || line.starts_with("/-") {
            comment += line.matches("/-").count();
            comment = comment.saturating_sub(line.matches("-/").count());
            continue;
        }
        let words: Vec<&str> = line.split("--").next().unwrap_or("").split_whitespace().collect();
        let known = |w: &&str| matches!(*w, "public" | "meta" | "private" | "import" | "module" | "prelude");
        if words.first().is_some_and(|w| !known(w)) {
            break;
        }
        if !words.is_empty() {
            out.push(words);
        }
    }
    out
}

/// The modules a file imports, read from its header.
pub fn imports(text: &str) -> Vec<String> {
    let modules = header(text).into_iter().filter_map(|line| {
        let at = line.iter().position(|w| *w == "import")?;
        Some(line[at + 1..].iter().filter(|w| **w != "all").map(|w| w.to_string()).collect::<Vec<_>>())
    });
    modules.flatten().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers() {
        let text = "/-\nCopyright\n-/\nmodule\n\npublic import A.B -- why\nimport all C\nmeta import D\n\ntheorem import_x : True\n";
        assert_eq!(imports(text), ["A.B", "C", "D"]);
    }

    #[test]
    fn longest_chain() {
        let f = |i: &[&str], t: f64| (i.iter().map(|s| s.to_string()).collect(), t);
        let files = HashMap::from([
            ("A".into(), f(&[], 1.0)),
            ("B".into(), f(&["A"], 5.0)),
            ("C".into(), f(&["A"], 2.0)),
            ("D".into(), f(&["C"], 9.0)),
            ("X".into(), f(&["Y"], 1.0)),
            ("Y".into(), f(&["X"], 1.0)),
        ]);
        let w = weights(&files);
        assert_eq!((w["A"], w["C"], w["B"]), (12.0, 11.0, 5.0));
    }

    #[test]
    fn an_older_look_at_the_files_does_not_win() {
        let dir = std::env::temp_dir().join(format!("lbs-test-order-{}", std::process::id()));
        let w = Arc::new(Workspace::open(dir.clone(), "w".into()).unwrap());
        let newer = w.begin(&mut w.lock(), 20).unwrap();
        assert!(w.begin(&mut w.lock(), 10).is_err_and(|e| e.to_string() == wire::CHANGED));
        assert!(w.begin(&mut w.lock(), 30).is_ok());
        drop(newer);
        // Alone, the clock does not matter; it may have been set back.
        assert!(w.begin(&mut w.lock(), 5).is_ok());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn links_do_not_lead_out() {
        let dir = std::env::temp_dir().join(format!("lbs-test-{}", std::process::id()));
        let w = Workspace::open(dir.clone(), "w".into()).unwrap();
        std::os::unix::fs::symlink("/etc", w.project().join("out")).unwrap();
        // Nor when a directory became empty.
        let victim = dir.join("victim/b");
        fs::create_dir_all(&victim).unwrap();
        std::os::unix::fs::symlink(dir.join("victim"), w.project().join("a")).unwrap();
        assert!(!safefs::remove_directory(&w.project(), "a/b") && victim.is_dir());
        assert!(!safefs::is_directory(&w.project(), "a/b"));
        fs::remove_file(w.project().join("a")).unwrap();
        // Nor does a build directory that is a link.
        let precious = dir.join("precious/packages/p");
        fs::create_dir_all(&precious).unwrap();
        let _ = fs::remove_dir_all(w.project().join(".lake"));
        std::os::unix::fs::symlink(dir.join("precious"), w.project().join(".lake")).unwrap();
        w.install(&mut w.lock(), &[], &BTreeMap::from([("p".to_string(), PathBuf::new())])).unwrap();
        assert!(precious.is_dir() && w.project().join(".lake/packages/p").is_dir());
        assert!(!w.project().join(".lake").symlink_metadata().unwrap().is_symlink());
        // A file takes the place of directories without files.
        fs::create_dir_all(w.project().join("d/e")).unwrap();
        safefs::write(&w.project(), "d", b"x", false).unwrap();
        assert!(safefs::read(&w.project(), "out/hostname").is_err());
        // Writing replaces the link instead of following it.
        safefs::write(&w.project(), "out/new", b"x", false).unwrap();
        assert!(w.project().join("out").symlink_metadata().unwrap().is_dir());
        assert!(safefs::write(&w.project(), "../up", b"x", false).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
