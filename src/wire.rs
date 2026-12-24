//! Frames shared by the client, the server and the compiler stand-in.
//!
//! A frame is a kind byte, a big-endian `u32` length and that many bytes.

use anyhow::{bail, Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::sync::Mutex;

pub const VERSION: u32 = 7;
const MAX_FRAME: usize = 1 << 30;
/// Of what is sent for `Hello::repository`: enough for several hundred thousand files.
pub const MAX_REPOSITORY: usize = 32 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    Hello = 1,
    Manifest,
    Blob,
    BlobsDone,
    Stdin,
    StdinEof,
    Ping,
    /// The server has this tree, and starts the command.
    TreeKnown,
    NeedManifest,
    NeedBlobs,
    Stdout,
    Stderr,
    File,
    Source,
    Exit,
    Fail,
    /// The stand-in should run the real tool itself, with these arguments.
    Exec,
    /// A part of the contents that the last `File` or `Source` announced.
    Data,
    /// The server asks whether everything before this arrived, and the client answers with the same
    /// and the time by its clock.
    Confirm,
    /// Nobody reads the output any more, as in `lake build | head`: 1 for stdout, 2 for stderr.
    OutputClosed,
    /// The server has room for another `Stdin`. None is sent without, or the input of a command
    /// that does not read it would block everything else.
    MoreInput,
    /// The first frame of a connection, which is short: version and token.
    Greeting,
    /// The server asks for what `Hello::repository` names, and the client answers with it.
    Repository,
}

impl Kind {
    fn from(byte: u8) -> Result<Kind> {
        use Kind::*;
        const ALL: [Kind; 23] = [
            Hello,
            Manifest,
            Blob,
            BlobsDone,
            Stdin,
            StdinEof,
            Ping,
            TreeKnown,
            NeedManifest,
            NeedBlobs,
            Stdout,
            Stderr,
            File,
            Source,
            Exit,
            Fail,
            Exec,
            Data,
            Confirm,
            OutputClosed,
            MoreInput,
            Greeting,
            Repository,
        ];
        ALL.get((byte as usize).wrapping_sub(1)).copied().with_context(|| format!("unknown frame kind {byte}"))
    }
}

pub fn send(w: &mut impl Write, kind: Kind, data: &[u8]) -> Result<()> {
    let mut head = [0u8; 5];
    head[0] = kind as u8;
    head[1..].copy_from_slice(&u32::try_from(data.len())?.to_be_bytes());
    if data.len() < 4096 {
        let mut all = Vec::with_capacity(5 + data.len());
        all.extend_from_slice(&head);
        all.extend_from_slice(data);
        w.write_all(&all)?;
    } else {
        w.write_all(&head)?;
        w.write_all(data)?;
    }
    w.flush()?;
    Ok(())
}

pub fn recv(r: &mut impl Read) -> Result<(Kind, Vec<u8>)> {
    recv_up_to(r, MAX_FRAME)
}

pub fn recv_up_to(r: &mut impl Read, max: usize) -> Result<(Kind, Vec<u8>)> {
    let mut head = [0u8; 5];
    r.read_exact(&mut head)?;
    let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
    if len > max {
        bail!("frame of {len} bytes");
    }
    let mut data = vec![0; len];
    r.read_exact(&mut data)?;
    Ok((Kind::from(head[0])?, data))
}

/// The failure after which a client looks at its files again.
pub const CHANGED: &str = "a file changed while it was sent";

pub fn send_json(w: &mut impl Write, kind: Kind, value: &impl Serialize) -> Result<()> {
    send(w, kind, &lz4_flex::compress_prepend_size(&serde_json::to_vec(value)?))
}

/// Sends a header and the contents it announces, letting others send in between.
pub fn send_with_data<W: Write>(w: &Mutex<W>, kind: Kind, header: &impl Serialize, data: &[u8]) -> Result<()> {
    send_json(&mut *w.lock().unwrap(), kind, header)?;
    for part in data.chunks(4 << 20) {
        let part = lz4_flex::compress_prepend_size(part);
        send(&mut *w.lock().unwrap(), Kind::Data, &part)?;
    }
    Ok(())
}

pub fn from_json<T: DeserializeOwned>(data: &[u8]) -> Result<T> {
    Ok(serde_json::from_slice(&unpack(data)?)?)
}

pub fn unpack(data: &[u8]) -> Result<Vec<u8>> {
    let size = data.get(..4).context("short compressed frame")?;
    if u32::from_le_bytes([size[0], size[1], size[2], size[3]]) as usize > MAX_FRAME {
        bail!("compressed frame is too large");
    }
    Ok(lz4_flex::decompress_size_prepended(data)?)
}

#[derive(Serialize, Deserialize)]
pub struct Greeting {
    pub version: u32,
    pub token: String,
}

#[derive(Serialize, Deserialize)]
pub struct Hello {
    /// Asks for the server's counters instead of a command.
    #[serde(default)]
    pub status: bool,
    #[serde(default)]
    pub workspace: String,
    #[serde(default)]
    pub root: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub argv: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub toolchain: Option<String>,
    /// No project around `cwd`: nothing is uploaded but the named files.
    #[serde(default)]
    pub projectless: bool,
    /// Files outside the project that the command line names.
    #[serde(default)]
    pub extra: Vec<Extra>,
    #[serde(default)]
    pub tree: String,
    /// Hash of what is known of the Git repository around the project: a line with the commit, empty
    /// if there is none yet, and then the output of `git ls-files --stage -z`.
    #[serde(default)]
    pub repository: Option<String>,
    /// When the client began to look at its files, in nanoseconds by its clock.
    #[serde(default)]
    pub scanned: u64,
    /// Dependencies whose sources the client holds: name to revision.
    #[serde(default)]
    pub sources: BTreeMap<String, String>,
    #[serde(default)]
    pub want_sources: bool,
}

#[derive(Serialize, Deserialize)]
pub struct Extra {
    pub path: String,
    pub text: Vec<u8>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Debug)]
pub enum Entry {
    File {
        hash: String,
        exec: bool,
    },
    Link {
        target: String,
    },
    /// An empty directory.
    Dir,
}

/// Project files by path relative to the root.
pub type Tree = BTreeMap<String, Entry>;

pub fn tree_digest(tree: &Tree) -> String {
    let mut h = blake3::Hasher::new();
    let empty = String::new();
    for (path, entry) in tree {
        let (tag, value) = match entry {
            Entry::File { hash, exec: false } => (b"f", hash),
            Entry::File { hash, exec: true } => (b"x", hash),
            Entry::Link { target } => (b"l", target),
            Entry::Dir => (b"d", &empty),
        };
        for part in [path.as_bytes(), tag, value.as_bytes()] {
            h.update(&(part.len() as u64).to_le_bytes());
            h.update(part);
        }
    }
    h.finalize().to_hex().to_string()
}

/// A project file that the command changed on the server.
#[derive(Serialize, Deserialize)]
pub struct Change {
    pub path: String,
    /// What the client had; `None` if the file is new.
    pub before: Option<Entry>,
    /// What it may have instead: versions sent before, of which it is not known whether they arrived.
    pub sent: Vec<Option<Entry>>,
    /// `None` if the command deleted the file.
    pub after: Option<Entry>,
    /// How many bytes of `Data` follow.
    pub size: u64,
}

/// Source files of one dependency, sent in several frames.
#[derive(Serialize, Deserialize)]
pub struct Source {
    pub package: String,
    pub rev: String,
    /// Names and sizes; the contents follow as `Data`, one after the other.
    pub files: Vec<(String, u64)>,
    pub last: bool,
}

/// What the compiler stand-in asks for.
#[derive(Serialize, Deserialize)]
pub struct ToolCall {
    pub tool: String,
    pub args: Vec<String>,
    pub cwd: String,
    pub env: BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize)]
pub struct ExecReply {
    pub args: Vec<String>,
    pub threads: Option<usize>,
}

/// Splits a path into its parts, refusing anything that could leave the root.
pub fn relative_parts(path: &str) -> Result<Vec<&str>> {
    let parts: Vec<&str> = path.split('/').collect();
    if path.is_empty() || path.contains('\0') || parts.iter().any(|p| matches!(*p, "" | "." | "..")) {
        bail!("bad relative path {path:?}");
    }
    Ok(parts)
}
