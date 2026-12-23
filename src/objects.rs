//! Every build file once, named by its content.
//!
//! A checkout holds links to these, which its commands see through a read-only mount: they can
//! replace a link by a file of their own, but not change what others use. Mathlib's files are hard
//! links to them, so that versions of Mathlib share what they have in common.

use crate::sandbox::OBJECTS;
use anyhow::{Context, Result};
use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::RwLock;
use std::time::Duration;

pub struct Objects {
    dir: PathBuf,
    next: AtomicU64,
    /// Shared to say that a file is needed, exclusive to delete one that is not.
    deleting: RwLock<()>,
}

/// Commands may open a file whose name they know, but not list the names: they are other
/// people's files.
const CLOSED: u32 = 0o311;

impl Objects {
    pub fn new(data: &Path) -> Result<Objects> {
        let dir = data.join("objects");
        fs::create_dir_all(dir.join("new"))?;
        for part in 0..256 {
            let part = dir.join(format!("{part:02x}"));
            fs::create_dir_all(&part)?;
            fs::set_permissions(part, fs::Permissions::from_mode(CLOSED))?;
        }
        for left in fs::read_dir(dir.join("new"))?.flatten() {
            fs::remove_file(left.path())?;
        }
        Ok(Objects { dir, next: AtomicU64::new(0), deleting: RwLock::default() })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn path(&self, digest: &str) -> PathBuf {
        self.dir.join(&digest[..2]).join(&digest[2..])
    }

    /// Where a link in a checkout points to.
    pub fn target(digest: &str) -> String {
        format!("{OBJECTS}/{}/{}", &digest[..2], &digest[2..])
    }

    /// The digest a link in a checkout stands for.
    pub fn linked(target: &Path) -> Option<String> {
        let name = target.to_str()?.strip_prefix(OBJECTS)?.strip_prefix('/')?.replacen('/', "", 1);
        (name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit())).then_some(name)
    }

    /// Whether all of these exist; if so, they stay for at least a day.
    pub fn need<'a>(&self, digests: impl IntoIterator<Item = &'a str>) -> bool {
        let _held = self.deleting.read().unwrap();
        digests.into_iter().all(|d| {
            let path = self.path(d);
            let there = path.is_file();
            crate::deps::touch(&path);
            there
        })
    }

    /// Takes over a file with this content. It has to be on the same file system.
    pub fn take(&self, file: &Path, digest: &str) -> Result<()> {
        if self.need([digest]) {
            return Ok(fs::remove_file(file)?);
        }
        let exec = fs::metadata(file)?.mode() & 0o100;
        fs::set_permissions(file, fs::Permissions::from_mode(if exec != 0 { 0o555 } else { 0o444 }))?;
        crate::deps::touch(file);
        fs::rename(file, self.path(digest)).with_context(|| format!("storing {}", file.display()))
    }

    pub fn put(&self, data: &[u8]) -> Result<String> {
        let digest = blake3::hash(data).to_hex().to_string();
        if !self.need([digest.as_str()]) {
            let tmp = self.dir.join("new").join(self.next.fetch_add(1, Ordering::Relaxed).to_string());
            fs::write(&tmp, data)?;
            self.take(&tmp, &digest)?;
        }
        Ok(digest)
    }

    /// Makes a file that nobody writes to share its content with the store.
    pub fn share(&self, file: &Path, digest: &str) -> Result<()> {
        let object = self.path(digest);
        if self.need([digest]) {
            let tmp = file.with_file_name(format!(".lbs-{}", self.next.fetch_add(1, Ordering::Relaxed)));
            if fs::metadata(file)?.mode() & 0o100 != 0 {
                fs::set_permissions(&object, fs::Permissions::from_mode(0o555))?;
            }
            // A file system allows only so many links to one file; then this one stays apart.
            if fs::hard_link(&object, &tmp).is_ok() {
                fs::rename(&tmp, file)?;
            }
            return Ok(());
        }
        let exec = fs::metadata(file)?.mode() & 0o100;
        fs::set_permissions(file, fs::Permissions::from_mode(if exec != 0 { 0o555 } else { 0o444 }))?;
        let _ = fs::hard_link(file, object);
        Ok(())
    }

    /// Deletes files that a crash of the machine left incomplete: those among the ones written or
    /// used in the hour before whose content is not what their name says.
    pub fn verify_recent(&self) -> Result<()> {
        let mut all = vec![];
        for part in 0..256 {
            for item in self.list(&format!("{part:02x}"))? {
                all.push((item.metadata()?.modified()?, item.path()));
            }
        }
        let Some(last) = all.iter().map(|a| a.0).max() else { return Ok(()) };
        for (time, path) in all {
            if last.duration_since(time).is_ok_and(|d| d < Duration::from_secs(3600)) {
                let digest = blake3::hash(&fs::read(&path)?).to_hex().to_string();
                if self.path(&digest) != path {
                    eprintln!("deleting the damaged file {}", path.display());
                    fs::remove_file(path)?;
                }
            }
        }
        Ok(())
    }

    fn list(&self, part: &str) -> Result<Vec<fs::DirEntry>> {
        let dir = self.dir.join(part);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o711))?;
        let names = fs::read_dir(&dir)?.flatten().collect();
        fs::set_permissions(&dir, fs::Permissions::from_mode(CLOSED))?;
        Ok(names)
    }

    pub fn size(&self, digest: &str) -> u64 {
        fs::metadata(self.path(digest)).map_or(0, |m| m.len())
    }

    /// Deletes what is neither in `used`, nor linked from a Mathlib or a running compile, nor was
    /// needed lately. Gives back the number of bytes.
    pub fn sweep(&self, used: &HashSet<String>, spare: Duration) -> Result<u64> {
        let mut freed = 0;
        for part in 0..256 {
            let part = format!("{part:02x}");
            for item in self.list(&part)? {
                if used.contains(&format!("{part}{}", item.file_name().to_string_lossy())) {
                    continue;
                }
                let _held = self.deleting.write().unwrap();
                let Ok(m) = item.metadata() else { continue };
                if m.nlink() == 1 && m.modified()?.elapsed().is_ok_and(|age| age > spare) {
                    fs::remove_file(item.path())?;
                    freed += m.len();
                }
            }
        }
        Ok(freed)
    }
}

/// The objects a checkout's build directories link to.
pub fn links(dir: &Path, found: &mut HashSet<String>) {
    let mut todo = vec![dir.to_path_buf()];
    while let Some(dir) = todo.pop() {
        for item in fs::read_dir(dir).into_iter().flatten().flatten() {
            match item.file_type() {
                Ok(t) if t.is_dir() => todo.push(item.path()),
                Ok(t) if t.is_symlink() => {
                    found.extend(fs::read_link(item.path()).ok().and_then(|t| Objects::linked(&t)))
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_once_and_deleted_when_unused() {
        let dir = std::env::temp_dir().join(format!("lbs-test-objects-{}", std::process::id()));
        let o = Objects::new(&dir).unwrap();
        let (a, b, c) = (o.put(b"a").unwrap(), o.put(b"b").unwrap(), o.put(b"c").unwrap());
        assert_eq!(o.put(b"a").unwrap(), a);
        assert_eq!(Objects::linked(Path::new(&Objects::target(&a))), Some(a.clone()));
        assert_eq!(Objects::linked(Path::new("/lean/objects/../../etc/passwd")), None);
        // Two versions of Mathlib with a file in common.
        for v in ["v1", "v2"] {
            fs::write(dir.join(v), "c").unwrap();
            o.share(&dir.join(v), &c).unwrap();
        }
        assert_eq!(fs::metadata(dir.join("v1")).unwrap().ino(), fs::metadata(dir.join("v2")).unwrap().ino());
        let used = HashSet::from([a.clone()]);
        assert_eq!(o.sweep(&used, Duration::from_secs(60)).unwrap(), 0);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(o.sweep(&used, Duration::ZERO).unwrap(), 1);
        // What a crash may leave.
        fs::set_permissions(o.path(&a), fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(o.path(&a), "").unwrap();
        o.verify_recent().unwrap();
        assert!(!o.need([a.as_str()]));
        o.put(b"a").unwrap();
        assert!(o.need([a.as_str(), c.as_str()]) && !o.need([b.as_str()]));
        crate::deps::remove_tree(&dir).unwrap();
    }
}
