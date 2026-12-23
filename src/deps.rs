//! Toolchains and dependencies: fetched once, and shared by every workspace.
//!
//! Mathlib and the packages it pins are prepared from Mathlib's own cache and then never change,
//! so all commands mount the same copy read-only. That is the one compiled Mathlib. Any other
//! dependency is checked out into the workspace; its modules come from the shared results.

use crate::config::Config;
use crate::objects::Objects;
use crate::sandbox::{Bwrap, TOOLCHAIN};
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

pub type Digest = [u8; 32];

pub struct Toolchain {
    /// elan's name for it, such as `leanprover/lean4:v4.32.0`.
    pub name: String,
    pub dir: PathBuf,
    /// Identifies the compiler itself.
    pub id: String,
    /// Whether `lean` can save and load elaboration states.
    pub saves_state: bool,
}

/// Mathlib and its dependencies, finished.
pub struct Base {
    pub packages: BTreeMap<String, PathBuf>,
    /// Digests of compiled files, by `package/path`.
    pub digests: HashMap<String, Digest>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Package {
    pub name: String,
    pub url: String,
    pub rev: String,
}

#[derive(Deserialize)]
struct Manifest {
    #[serde(default)]
    packages: Vec<serde_json::Value>,
    #[serde(rename = "packagesDir")]
    packages_dir: Option<String>,
}

pub struct Deps {
    config: Arc<Config>,
    objects: Arc<Objects>,
    toolchains: Mutex<HashMap<String, Arc<Toolchain>>>,
    bases: Mutex<HashMap<String, Arc<Base>>>,
    /// One lock per thing that is being fetched, so that it is fetched once.
    locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

pub type Say<'a> = &'a dyn Fn(&str);

pub fn is_revision(rev: &str) -> bool {
    rev.len() == 40 && rev.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The Git dependencies a manifest pins.
pub fn packages(manifest: &[u8]) -> Result<(Vec<Package>, Vec<serde_json::Value>)> {
    let manifest: Manifest = serde_json::from_slice(manifest).context("lake-manifest.json")?;
    if manifest.packages_dir.as_deref().is_some_and(|d| d != ".lake/packages") {
        bail!("a `packagesDir` other than .lake/packages is not supported by the build server");
    }
    let mut out = vec![];
    let mut raw = vec![];
    for p in manifest.packages {
        let get = |k: &str| p.get(k).and_then(|v| v.as_str()).unwrap_or_default().to_string();
        if get("type") != "git" {
            continue;
        }
        let name = get("name").replace(['«', '»'], "");
        crate::wire::relative_parts(&name)?;
        if name.contains('/') || name.starts_with('.') {
            bail!("unsupported package name {name:?}");
        }
        let (url, rev) = (get("url"), get("rev"));
        if url.starts_with('-') || !is_revision(&rev) {
            bail!("lake-manifest.json: {name} is not pinned to a commit");
        }
        out.push(Package { name, url, rev });
        raw.push(p);
    }
    Ok((out, raw))
}

impl Deps {
    pub fn new(config: Arc<Config>, objects: Arc<Objects>) -> Deps {
        Deps { config, objects, toolchains: Mutex::default(), bases: Mutex::default(), locks: Mutex::default() }
    }

    fn lock(&self, what: &str) -> Arc<Mutex<()>> {
        self.locks.lock().unwrap().entry(what.to_string()).or_default().clone()
    }

    fn data(&self, sub: &str) -> PathBuf {
        self.config.data_dir.join(sub)
    }

    pub fn toolchain(&self, spec: Option<&str>, say: Say) -> Result<Arc<Toolchain>> {
        let spec = spec.map(str::trim).filter(|s| !s.is_empty()).or(self.config.default_toolchain.as_deref());
        let spec = spec.context("no lean-toolchain file here, and the server has no default toolchain")?;
        let (repo, tag) = match spec.split_once(':') {
            Some((repo, tag)) => (repo.to_string(), tag.to_string()),
            None => ("leanprover/lean4".to_string(), spec.to_string()),
        };
        let tag = if tag.starts_with(|c: char| c.is_ascii_digit()) { format!("v{tag}") } else { tag };
        let plain = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b));
        if !plain(&tag) || repo.split('/').count() != 2 || !repo.split('/').all(|p| plain(p) && !p.starts_with('.')) {
            bail!("the build server needs an exact Lean version, not {spec:?}");
        }
        let name = format!("{repo}:{tag}");
        let lock = self.lock(&name);
        let _held = lock.lock().unwrap();
        if let Some(t) = self.toolchains.lock().unwrap().get(&name) {
            return Ok(t.clone());
        }
        let dir_name = name.replace('/', "--").replace(':', "---");
        let own = self.data("toolchains");
        let mut dir = None;
        for d in self.config.toolchain_dirs.iter().chain([&own]) {
            if d.join(&dir_name).join("bin/lean").is_file() {
                dir = Some(fs::canonicalize(d.join(&dir_name))?);
                break;
            }
        }
        let dir = match dir {
            Some(d) => d,
            None => {
                say(&format!("downloading Lean {tag}"));
                self.download(&repo, &tag, &own.join(&dir_name))?;
                own.join(&dir_name)
            }
        };
        let mut h = blake3::Hasher::new();
        h.update(name.as_bytes());
        for part in ["bin", "lib/lean"] {
            let mut files: Vec<_> = fs::read_dir(dir.join(part))?.flatten().map(|e| e.path()).collect();
            files.sort();
            for f in files.iter().filter(|f| f.is_file()) {
                let name = f.file_name().unwrap().to_string_lossy().into_owned();
                if name == "lean" || name == "leanir" || name.contains(".so") {
                    h.update(name.as_bytes());
                    h.update(blake3::hash(&fs::read(f)?).as_bytes());
                }
            }
        }
        let help = {
            let mut b = Bwrap::new(&self.config, false);
            b.bind(false, &dir, TOOLCHAIN);
            let out = b.command("/", &format!("{TOOLCHAIN}/bin/lean"), &["--help".into()]).output();
            let out = out.context("cannot run bwrap")?;
            if !out.status.success() {
                bail!("cannot run lean {tag} in the sandbox: {}", String::from_utf8_lossy(&out.stderr));
            }
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        let t = Arc::new(Toolchain {
            name: name.clone(),
            id: h.finalize().to_hex().to_string(),
            saves_state: help.contains("--incr-save"),
            dir,
        });
        self.toolchains.lock().unwrap().insert(name, t.clone());
        Ok(t)
    }

    fn download(&self, repo: &str, tag: &str, to: &Path) -> Result<()> {
        let repo =
            if tag.starts_with("nightly") && repo == "leanprover/lean4" { "leanprover/lean4-nightly" } else { repo };
        let file = format!("lean-{}-linux.tar.zst", tag.strip_prefix('v').unwrap_or(tag));
        let url = format!("https://github.com/{repo}/releases/download/{tag}/{file}");
        let tmp = to.with_extension("partial");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp)?;
        let archive = tmp.join("archive");
        run(Command::new("curl").args(["-fsSL", "--retry", "3", "--proto", "=https", "-o"]).arg(&archive).arg(&url))?;
        run(Command::new("tar").args(["--zstd", "--strip-components=1", "-xf"]).arg(&archive).arg("-C").arg(&tmp))?;
        fs::remove_file(&archive)?;
        fs::rename(&tmp, to)?;
        Ok(())
    }

    /// The checked-out sources of a package.
    pub fn source(&self, p: &Package, say: Say) -> Result<PathBuf> {
        let dir = self.data("sources").join(&blake3::hash(p.url.as_bytes()).to_hex()[..16]).join(&p.rev);
        let lock = self.lock(&dir.to_string_lossy());
        let _held = lock.lock().unwrap();
        if dir.is_dir() {
            touch(&dir);
            return Ok(dir);
        }
        say(&format!("fetching {} at {}", p.name, &p.rev[..9]));
        let tmp = dir.with_extension("partial");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp)?;
        let git = |args: &[&str]| {
            run(Command::new("git")
                .arg("-C")
                .arg(&tmp)
                .args(["-c", "core.hooksPath=/dev/null", "-c", "advice.detachedHead=false"])
                .args(args)
                // A manifest comes from an agent: no transports that run commands.
                .env("GIT_ALLOW_PROTOCOL", &self.config.git_protocols)
                .env("GIT_TERMINAL_PROMPT", "0"))
        };
        git(&["init", "-q"])?;
        git(&["remote", "add", "origin", &p.url])?;
        git(&["fetch", "-q", "--depth", "1", "origin", &p.rev]).with_context(|| format!("fetching {}", p.url))?;
        git(&["checkout", "-q", "FETCH_HEAD"])?;
        fs::rename(&tmp, &dir)?;
        Ok(dir)
    }

    /// Finds or prepares Mathlib for a project, if it uses Mathlib as Mathlib pins its packages.
    pub fn base(
        &self,
        all: &[Package],
        raw: &[serde_json::Value],
        toolchain: &Toolchain,
        say: Say,
    ) -> Result<Option<Arc<Base>>> {
        let Some(at) = all.iter().position(|p| p.name == "mathlib") else { return Ok(None) };
        let source = self.source(&all[at], say)?;
        let (own, _) = packages(&fs::read(source.join("lake-manifest.json"))?)?;
        let mut chosen = vec![at];
        for p in &own {
            match all.iter().position(|q| q.name == p.name && q.rev == p.rev) {
                Some(i) => chosen.push(i),
                None => {
                    say(&format!(
                        "this project uses another {} than Mathlib, so Mathlib is compiled from source",
                        p.name
                    ));
                    return Ok(None);
                }
            }
        }
        let theirs = fs::read_to_string(source.join("lean-toolchain")).unwrap_or_default();
        if theirs.trim() != toolchain.name {
            say(&format!("Mathlib at {} is for {}, so it is compiled from source", &all[at].rev[..9], theirs.trim()));
            return Ok(None);
        }
        let mut h = blake3::Hasher::new();
        h.update(b"base 1");
        h.update(toolchain.id.as_bytes());
        for &i in &chosen {
            h.update(format!("\0{}\0{}\0{}", all[i].name, all[i].url, all[i].rev).as_bytes());
        }
        let key = h.finalize().to_hex()[..32].to_string();
        let lock = self.lock(&key);
        let _held = lock.lock().unwrap();
        let dir = self.data("bases").join(&key);
        if let Some(b) = self.bases.lock().unwrap().get(&key) {
            touch(&dir);
            return Ok(Some(b.clone()));
        }
        if !dir.is_dir() {
            let packages: Vec<&Package> = chosen.iter().map(|&i| &all[i]).collect();
            let raw: Vec<&serde_json::Value> = chosen.iter().map(|&i| &raw[i]).collect();
            self.prepare(&dir, &packages, &raw, toolchain, say)?;
        }
        touch(&dir);
        let digests: HashMap<String, String> = serde_json::from_slice(&fs::read(dir.join("digests.json"))?)?;
        let digests =
            digests.into_iter().map(|(k, v)| Ok((k, *blake3::Hash::from_hex(v)?.as_bytes()))).collect::<Result<_>>()?;
        let packages = chosen.iter().map(|&i| (all[i].name.clone(), dir.join("packages").join(&all[i].name))).collect();
        let base = Arc::new(Base { packages, digests });
        self.bases.lock().unwrap().insert(key, base.clone());
        Ok(Some(base))
    }

    fn prepare(
        &self,
        dir: &Path,
        packages: &[&Package],
        raw: &[&serde_json::Value],
        t: &Toolchain,
        say: Say,
    ) -> Result<()> {
        say("preparing Mathlib; this happens once for each version");
        let tmp = dir.with_extension("partial");
        if tmp.exists() {
            remove_tree(&tmp)?;
        }
        let project = tmp.join("project");
        let into = project.join(".lake/packages");
        fs::create_dir_all(&into)?;
        for p in packages {
            copy_tree(&self.source(p, say)?, &into.join(&p.name))?;
        }
        let entry = &packages[0];
        fs::write(
            project.join("lakefile.toml"),
            format!(
                "name = \"prepare\"\n[[require]]\nname = \"mathlib\"\ngit = {:?}\nrev = \"{}\"\n",
                entry.url, entry.rev
            ),
        )?;
        fs::write(project.join("lean-toolchain"), &t.name)?;
        let mut entries: Vec<serde_json::Value> = raw.iter().map(|v| (*v).clone()).collect();
        for (i, e) in entries.iter_mut().enumerate() {
            e["inherited"] = (i > 0).into();
        }
        entries[0]["inputRev"] = entry.rev.clone().into();
        let manifest = serde_json::json!({
            "version": "1.1.0", "packagesDir": ".lake/packages", "packages": entries,
            "name": "prepare", "lakeDir": ".lake",
        });
        fs::write(project.join("lake-manifest.json"), serde_json::to_vec_pretty(&manifest)?)?;
        let archives = tmp.join("archives");
        fs::create_dir_all(&archives)?;
        let lake = |args: &[&str]| {
            let mut b = Bwrap::new(&self.config, true);
            b.bind(false, &t.dir, TOOLCHAIN);
            b.bind(true, &project, "/project").bind(true, &archives, "/archives");
            b.env("MATHLIB_CACHE_DIR", "/archives").env("LAKE_ARTIFACT_CACHE", "false");
            b.env("LEAN_NUM_THREADS", &self.config.cores.to_string());
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            run(&mut b.command("/project", &format!("{TOOLCHAIN}/bin/lake"), &args))
        };
        lake(&["exe", "cache", "get"]).context("downloading Mathlib's cache")?;
        lake(&["build", "--no-build", "Mathlib"]).context("Mathlib's cache is incomplete for this version")?;
        // Agents run these with `lake exe`, which could not build them in a read-only package.
        for p in packages {
            for exe in executables(&into.join(&p.name)) {
                if let Err(e) = lake(&["build", &format!("@{}/{exe}:exe", p.name)]) {
                    eprintln!("could not build {}/{exe}: {e:#}", p.name);
                }
            }
        }
        remove_tree(&archives)?;
        let mut digests = digest_tree(&into)?;
        // Versions of Mathlib have most files in common.
        for (path, digest) in &digests {
            self.objects.share(&into.join(path), digest)?;
        }
        digests.retain(|path, _| is_compiled(path));
        fs::write(tmp.join("digests.json"), serde_json::to_vec(&digests)?)?;
        fs::rename(&into, tmp.join("packages"))?;
        remove_tree(&project)?;
        // Used for a long time without another look.
        run(Command::new("sync").arg("-f").arg(&tmp))?;
        fs::rename(&tmp, dir)?;
        Ok(())
    }

    /// Whether a finished Mathlib is loaded and may be mounted somewhere.
    pub fn forget(&self, key: &str) -> bool {
        let mut bases = self.bases.lock().unwrap();
        match bases.get(key) {
            Some(b) if Arc::strong_count(b) > 1 => false,
            _ => {
                bases.remove(key);
                true
            }
        }
    }
}

fn executables(package: &Path) -> Vec<String> {
    let mut out = vec![];
    if let Ok(text) = fs::read_to_string(package.join("lakefile.lean")) {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("lean_exe ") {
                out.extend(rest.split_whitespace().next().map(|n| n.replace(['«', '»'], "")));
            }
        }
    }
    if let Some(table) =
        fs::read_to_string(package.join("lakefile.toml")).ok().and_then(|t| t.parse::<toml::Table>().ok())
    {
        for exe in table.get("lean_exe").and_then(|v| v.as_array()).into_iter().flatten() {
            out.extend(exe.get("name").and_then(|n| n.as_str()).map(String::from));
        }
    }
    out.retain(|n| !n.to_lowercase().contains("test"));
    out
}

pub fn is_compiled(name: &str) -> bool {
    [".olean", ".olean.server", ".olean.private", ".ir", ".ir.sig"].iter().any(|e| name.ends_with(e))
}

fn digest_tree(root: &Path) -> Result<BTreeMap<String, String>> {
    let mut files = vec![];
    let mut todo = vec![root.to_path_buf()];
    while let Some(dir) = todo.pop() {
        for e in fs::read_dir(&dir)? {
            let e = e?;
            if e.file_type()?.is_dir() {
                todo.push(e.path());
            } else if e.file_type()?.is_file()
                && e.path().to_string_lossy().contains("/.lake/build/")
                && e.metadata()?.len() > 1024
            {
                files.push(e.path());
            }
        }
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let out = Mutex::new(BTreeMap::new());
    let workers = std::thread::available_parallelism().map_or(2, |n| n.get()).min(8);
    std::thread::scope(|s| -> Result<()> {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                s.spawn(|| -> Result<()> {
                    while let Some(f) = files.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
                        let hash = blake3::hash(&fs::read(f)?).to_hex().to_string();
                        out.lock().unwrap().insert(f.strip_prefix(root)?.to_string_lossy().into_owned(), hash);
                    }
                    Ok(())
                })
            })
            .collect();
        handles.into_iter().try_for_each(|h| h.join().unwrap())
    })?;
    Ok(out.into_inner().unwrap())
}

pub fn touch(path: &Path) {
    if let Ok(f) = fs::File::open(path) {
        let _ = f.set_modified(std::time::SystemTime::now());
    }
}

pub fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    run(Command::new("cp").args(["-a", "--reflink=auto", "--"]).arg(from).arg(to))
}

/// Deletes a tree even if parts of it are read-only.
pub fn remove_tree(path: &Path) -> Result<()> {
    if fs::remove_dir_all(path).is_ok() || !path.exists() {
        return Ok(());
    }
    let mut todo = vec![path.to_path_buf()];
    while let Some(dir) = todo.pop() {
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755))?;
        for e in fs::read_dir(&dir)?.flatten() {
            if e.file_type()?.is_dir() {
                todo.push(e.path());
            }
        }
    }
    Ok(fs::remove_dir_all(path)?)
}

fn run(c: &mut Command) -> Result<()> {
    let program = c.get_program().to_string_lossy().into_owned();
    let out = c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).output();
    let out = out.with_context(|| format!("cannot run {program}"))?;
    if !out.status.success() {
        let mut text = out.stdout;
        text.write_all(&out.stderr)?;
        let text = String::from_utf8_lossy(&text);
        let tail: Vec<&str> = text.trim().lines().rev().take(15).collect();
        bail!("{program} failed ({}):\n{}", out.status, tail.into_iter().rev().collect::<Vec<_>>().join("\n"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifests_are_checked() {
        let entry = |name: &str, url: &str, rev: &str| {
            serde_json::to_vec(
                &serde_json::json!({"packages": [{"type": "git", "name": name, "url": url, "rev": rev}]}),
            )
            .unwrap()
        };
        let rev = "0123456789012345678901234567890123456789";
        assert_eq!(packages(&entry("«a-b»", "https://x", rev)).unwrap().0[0].name, "a-b");
        assert!(packages(&entry("../x", "https://x", rev)).is_err());
        assert!(packages(&entry("a", "--upload-pack=x", rev)).is_err());
        assert!(packages(&entry("a", "https://x", "main")).is_err());
    }
}
