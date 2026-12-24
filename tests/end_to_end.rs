//! Runs a real server and pods without Lean. Needs bubblewrap and an elan toolchain; set
//! `LBS_TEST_TOOLCHAIN` to choose one (default `leanprover/lean4:v4.32.0`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

const PROGRAM: &str = env!("CARGO_BIN_EXE_lean-build-server");
const ROOT: &str = "/task/work";

fn toolchains() -> PathBuf {
    let home = std::env::var("ELAN_HOME").unwrap_or_else(|_| std::env::var("HOME").unwrap() + "/.elan");
    PathBuf::from(home).join("toolchains")
}

fn toolchain() -> String {
    std::env::var("LBS_TEST_TOOLCHAIN").unwrap_or_else(|_| "leanprover/lean4:v4.32.0".into())
}

struct Server {
    dir: PathBuf,
    child: Child,
    address: String,
}

impl Server {
    fn start(remote: bool) -> Server {
        Server::start_with(remote, |_| {})
    }

    fn start_with(remote: bool, prepare: impl Fn(&Path)) -> Server {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let dir = PathBuf::from(format!("{}/{}-{n}", env!("CARGO_TARGET_TMPDIR"), std::process::id()));
        remove(&dir);
        fs::create_dir_all(dir.join("bin")).unwrap();
        for tool in ["lake", "lean"] {
            fs::copy(PROGRAM, dir.join("bin").join(tool)).unwrap();
        }
        fs::write(dir.join("token"), "secret\n").unwrap();
        let address = if remote {
            let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
            format!("127.0.0.1:{port}")
        } else {
            format!("unix:{}/socket", dir.display())
        };
        let config = format!(
            "listen = [{address:?}]\ntoken_file = {:?}\ndata_dir = {:?}\ncores = 3\nmemory_mb = 6000\ntoolchain_dirs = [{:?}]\ndefault_toolchain = {:?}\n",
            dir.join("token"),
            dir.join("data-in-a-directory-whose-path-is-longer-than-the-107-bytes-that-fit-into-a-socket-address"),
            toolchains(),
            toolchain()
        );
        fs::write(dir.join("config.toml"), config).unwrap();
        prepare(&dir);
        let mut server = Server { child: Server::spawn(&dir), dir, address };
        server.wait();
        server
    }

    fn spawn(dir: &Path) -> Child {
        let log = fs::File::options().create(true).append(true).open(dir.join("log")).unwrap();
        let path = format!("{}:{}", dir.join("server-bin").display(), std::env::var("PATH").unwrap());
        let mut c = Command::new(PROGRAM);
        c.arg("serve").arg(dir.join("config.toml")).env("PATH", path).stderr(log).spawn().unwrap()
    }

    fn wait(&mut self) {
        let until = Instant::now() + Duration::from_secs(10);
        while !self.log().contains("listening") {
            assert!(Instant::now() < until && self.child.try_wait().unwrap().is_none(), "{}", self.log());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn log(&self) -> String {
        fs::read_to_string(self.dir.join("log")).unwrap_or_default()
    }

    fn pod(&self, name: &str) -> Pod<'_> {
        let dir = self.dir.join(name);
        fs::create_dir_all(dir.join("T")).unwrap();
        fs::write(dir.join("lean-toolchain"), toolchain() + "\n").unwrap();
        let config = "name = \"t\"\ndefaultTargets = [\"T\", \"app\"]\n[[lean_lib]]\nname = \"T\"\n\
                      [[lean_exe]]\nname = \"app\"\nroot = \"Main\"\n";
        fs::write(dir.join("lakefile.toml"), config).unwrap();
        let pod = Pod { server: self, dir, root: ROOT };
        pod.write("T/A.lean", "def a := 1\n");
        pod.write("T/B.lean", "import T.A\ntheorem ab : a = 1 := rfl\n#check ab\n");
        pod.write("T/C.lean", "import T.B\ndef c := a + 1\ntheorem s : c = 2 := by sorry\n");
        pod.write("T.lean", "import T.C\n");
        pod.write("Main.lean", "import T\ndef main (args : List String) : IO Unit := IO.println s!\"c={c} {args}\"\n");
        pod
    }

    fn count(&self, what: &str) -> u64 {
        let out = Command::new(PROGRAM)
            .arg("status")
            .env("LBS_ADDRESS", &self.address)
            .env("LBS_TOKEN", "secret")
            .output()
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        v[what].as_u64().unwrap()
    }

    fn wait_for(&self, what: &str, number: u64) {
        let until = Instant::now() + Duration::from_secs(60);
        while self.count(what) < number {
            assert!(Instant::now() < until, "{what} is {}: {}", self.count(what), self.log());
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn processes(&self, what: &str) -> usize {
        let out = Command::new("pgrep").args(["-f", what]).output().unwrap();
        String::from_utf8_lossy(&out.stdout).lines().count()
    }
}

/// Deletes a tree with directories that cannot be listed or written.
fn remove(dir: &Path) {
    let script = "find \"$0\" -type d ! -perm -700 -exec chmod u+rwx {} +; rm -rf \"$0\"";
    let _ = Command::new("sh").args(["-c", script]).arg(dir).stderr(Stdio::null()).status();
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if !std::thread::panicking() {
            remove(&self.dir);
        }
    }
}

struct Pod<'a> {
    server: &'a Server,
    dir: PathBuf,
    root: &'static str,
}

/// A system without Lean, with the project at its usual place.
fn sandbox(dir: &Path, root: &str) -> Command {
    let mut c = Command::new("bwrap");
    c.args(["--die-with-parent", "--unshare-pid", "--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp", "--clearenv"]);
    c.args(["--ro-bind", "/usr", "/usr", "--ro-bind", "/etc", "/etc", "--symlink", "usr/bin", "/bin"]);
    c.args(["--symlink", "usr/lib", "/lib", "--symlink", "usr/lib64", "/lib64", "--setenv", "HOME", "/tmp"]);
    c.arg("--bind").arg(dir).arg(root).args(["--chdir", root]).stdin(Stdio::null());
    c
}

impl Pod<'_> {
    fn write(&self, path: &str, text: &str) {
        fs::write(self.dir.join(path), text).unwrap();
    }

    fn command(&self, script: &str) -> Command {
        let mut c = sandbox(&self.dir, self.root);
        c.arg("--ro-bind").arg(self.server.dir.join("bin")).arg("/opt/thin");
        if let Some(socket) = self.server.address.strip_prefix("unix:") {
            c.args(["--bind", socket, "/run/server"]).args(["--setenv", "LBS_ADDRESS", "unix:/run/server"]);
        } else {
            c.args(["--setenv", "LBS_ADDRESS", &self.server.address]);
        }
        c.args(["--setenv", "PATH", "/opt/thin:/usr/bin", "--setenv", "LBS_TOKEN", "secret"]);
        c.args(["bash", "-c", script]);
        c
    }

    fn run(&self, script: &str) -> (i32, String) {
        finish(self.command(script))
    }

    /// The same script with the real toolchain and nothing of ours, on a copy of the project.
    fn stock(&self, script: &str) -> (i32, String) {
        let copy = self.dir.with_extension("stock");
        if !copy.exists() {
            fs::create_dir(&copy).unwrap();
        }
        let sources = "cp -a T T.lean Main.lean lakefile.toml lean-toolchain";
        assert!(Command::new("bash")
            .args(["-c", &format!("{sources} \"$0\"")])
            .arg(&copy)
            .current_dir(&self.dir)
            .status()
            .unwrap()
            .success());
        let mut c = sandbox(&copy, self.root);
        let real = toolchains().join(toolchain().replace('/', "--").replace(':', "---"));
        c.arg("--ro-bind").arg(fs::canonicalize(real).unwrap()).arg("/lean/toolchain");
        c.args(["--setenv", "PATH", "/lean/toolchain/bin:/usr/bin", "bash", "-c", script]);
        finish(c)
    }
}

fn finish(mut c: Command) -> (i32, String) {
    let out = c.output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    (out.status.code().unwrap_or(-1), text)
}

/// Output without times and without the order in which independent modules finish.
fn normal(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = text
        .lines()
        .filter(|l| !l.contains("no previous manifest") && !l.contains("toolchain not updated"))
        .map(|l| {
            let l = match (l.find(" ["), l.find("] ")) {
                (Some(a), Some(b)) if a < b && a < 6 => format!("{}{}", &l[..a], &l[b + 1..]),
                _ => l.to_string(),
            };
            match l.rfind(" (") {
                Some(at) if l.ends_with("s)") => l[..at].to_string(),
                _ => l,
            }
        })
        .collect();
    lines.sort();
    lines
}

fn behaves_like_stock(remote: bool) {
    let server = Server::start(remote);
    let pod = server.pod("a");
    let same = |script: &str| {
        let (ours, stock) = (pod.run(script), pod.stock(script));
        assert_eq!((ours.0, normal(&ours.1)), (stock.0, normal(&stock.1)), "{script}\n{}\n{}", ours.1, stock.1);
        ours
    };
    assert_eq!(same("lake build").0, 0);
    same("lake build");
    same("lake env lean T/C.lean");
    same("lake lean T/B.lean");
    same("cd T && lake env lean C.lean");
    assert!(same("lake exe app 'two words' x").1.contains("c=2 [two words, x]"));
    assert_eq!(same("echo '#eval 1+1' | lake env lean --stdin").1, "2\n");
    same("mkdir -p '/tmp/x y' && echo 'example : 1 = 2 := rfl' > '/tmp/x y/t.lean' && lean '/tmp/x y/t.lean'");
    same("lake build Nope");
    same("lean --version");
    same("lake env printenv LEAN_PATH");
    pod.write("T/B.lean", "import T.A\ntheorem ab : a = 2 := rfl\n");
    assert_eq!(same("lake build").0, 1);
    assert_eq!(same("lake build").0, 1);
    pod.write("T/B.lean", "import T.A\ntheorem ab : a = 1 := by\n");
    assert_eq!(same("lake build").0, 1);
    pod.write("T/B.lean", "import T.A\n-- better\ntheorem ab : a = 1 := rfl\n");
    assert_eq!(same("lake build").0, 0);
    assert_eq!(fs::read_dir(pod.dir.join(".lake")).unwrap().count(), 1, "only our index is in the pod's .lake");
}

#[test]
fn behaves_like_stock_locally() {
    behaves_like_stock(false);
}

#[test]
fn behaves_like_stock_remotely() {
    behaves_like_stock(true);
}

#[test]
fn nothing_is_compiled_twice() {
    let mut server = Server::start(false);
    let slow = "import T.A\nset_option maxRecDepth 100000 in\n#eval (List.range 3000000).foldl (· + ·) 0\n";
    {
        let (a, b) = (server.pod("a"), server.pod("b"));
        a.write("T/B.lean", slow);
        b.write("T/B.lean", slow);
        // At the same time: whoever comes second waits for the first.
        let (one, two) = (a.command("lake build T").output(), b.command("lake build T").output());
        assert!(one.unwrap().status.success() && two.unwrap().status.success());
        assert_eq!(server.count("compiled"), 4);
        std::thread::scope(|s| {
            for pod in [&a, &b] {
                pod.write("T/A.lean", "def a := 1\n-- new\n#eval (List.range 2000000).foldl (· + ·) 0\n");
            }
            let runs: Vec<_> = [&a, &b].map(|p| s.spawn(|| p.run("lake build T"))).into();
            runs.into_iter().for_each(|r| assert_eq!(r.join().unwrap().0, 0));
        });
        // `A` once more, and what follows only if its result differs.
        assert!(server.count("compiled") <= 8, "{}", server.count("compiled"));
        assert!(server.count("joined") + server.count("from_results") >= 5);
    }
    // Results outlive the server.
    let before = server.pod("c");
    before.write("T/B.lean", slow);
    drop(before);
    server.child.kill().unwrap();
    server.child.wait().unwrap();
    fs::write(server.dir.join("log"), "").unwrap();
    server.child = Server::spawn(&server.dir);
    server.wait();
    let c = Pod { server: &server, dir: server.dir.join("c"), root: ROOT };
    assert_eq!(c.run("lake build T").0, 0);
    assert_eq!(server.count("compiled"), 0);
}

#[test]
fn files_written_and_edited() {
    let server = Server::start(false);
    let pod = server.pod("a");
    pod.write("gen.lean", "def main : IO Unit := IO.FS.writeFile \"New.lean\" \"-- made\\n\"\n");
    assert_eq!(pod.run("lake env lean --run gen.lean").0, 0);
    assert_eq!(fs::read_to_string(pod.dir.join("New.lean")).unwrap(), "-- made\n");
    // An edit made while the command runs wins.
    pod.write(
        "gen.lean",
        "def main : IO Unit := do\n  IO.sleep 2500\n  IO.FS.writeFile \"New.lean\" \"-- theirs\\n\"\n",
    );
    let (code, text) = pod.run("(sleep 1; echo '-- mine' > New.lean) & lake env lean --run gen.lean; wait");
    assert!(code == 0 && text.contains("kept the version here"), "{text}");
    assert_eq!(fs::read_to_string(pod.dir.join("New.lean")).unwrap(), "-- mine\n");
    // The next command sees it, and deletions travel both ways.
    pod.write(
        "gen.lean",
        "def main : IO Unit := do\n  IO.print (← IO.FS.readFile \"New.lean\")\n  IO.FS.removeFile \"New.lean\"\n",
    );
    assert_eq!(pod.run("lake env lean --run gen.lean"), (0, "-- mine\n".into()));
    assert!(!pod.dir.join("New.lean").exists());
    fs::remove_file(pod.dir.join("T/C.lean")).unwrap();
    assert_eq!(pod.run("lake build T").0, 1);
}

#[test]
fn a_file_read_while_compiling_counts_as_input() {
    let server = Server::start(false);
    let (a, b) = (server.pod("a"), server.pod("b"));
    let text = "import Lean\nopen Lean Elab Command in\nelab \"load\" : command => do\n  logInfo (← IO.FS.readFile \"note.txt\")\nload\n";
    for (pod, note) in [(&a, "first"), (&b, "second")] {
        pod.write("T/A.lean", text);
        pod.write("note.txt", note);
        let (code, out) = pod.run("lake build T.A");
        assert!(code == 0 && out.contains(note), "{out}");
    }
    // The macro may come from an import, where the text of the file does not show it.
    for (pod, note) in [(&a, "third"), (&b, "fourth")] {
        pod.write("T/A.lean", &text.replace("load\n", "\n").replace("elab \"", "elab \"load"));
        pod.write("T/A.lean", &text[..text.len() - 5]);
        pod.write("T/B.lean", "import T.A\nload\n");
        pod.write("note.txt", note);
        let (code, out) = pod.run("lake build T.B");
        assert!(code == 0 && out.contains(note), "{out}");
    }
}

#[test]
fn stopping_a_command_stops_its_work() {
    let server = Server::start(true);
    let pod = server.pod("a");
    pod.write("T/A.lean", "#eval (IO.sleep 60123 : IO Unit)\n");
    let (code, _) = pod.run("timeout 3 lake build T.A");
    assert_eq!(code, 124);
    let data = server.dir.join("data-in").display().to_string();
    let until = Instant::now() + Duration::from_secs(5);
    while server.processes(&format!("bwrap.*{data}")) > 0 {
        assert!(Instant::now() < until, "still running");
        std::thread::sleep(Duration::from_millis(100));
    }
    // Two wait for the same file; one leaving does not disturb the other.
    let other = server.pod("b");
    for p in [&pod, &other] {
        p.write("T/A.lean", "#eval (IO.sleep 5000 : IO Unit)\n");
    }
    std::thread::scope(|s| {
        let first = s.spawn(|| pod.run("timeout 3 lake build T.A"));
        std::thread::sleep(Duration::from_millis(1000));
        assert_eq!(other.run("lake build T.A").0, 0);
        assert_eq!(first.join().unwrap().0, 124);
    });
    assert_eq!(server.count("joined"), 1);
    // What a killed command wrote is unknown to the pod, so the next command must not see it.
    pod.write("gen.lean", "def main : IO Unit := do\n  IO.FS.writeFile \"T/A.lean\" \"def a := 5\"\n  IO.FS.writeFile \"x\" \"\"\n  IO.sleep 60000\n");
    pod.write("T/A.lean", "def a := 1\n#eval a\n");
    assert_eq!(pod.run("timeout 3 lake env lean --run gen.lean").0, 124);
    std::thread::sleep(Duration::from_millis(500));
    let (code, text) = pod.run("(lake env ls; lake env lean T/A.lean) 2>/dev/null");
    assert!(code == 0 && text.ends_with("1\n") && !text.contains("\nx\n"), "{text}");
}

#[test]
fn edits_while_files_are_sent() {
    let server = Server::start(false);
    let pod = server.pod("a");
    // Large enough that the edits fall into scanning and sending.
    let script =
        "head -c 60000000 /dev/urandom > big; (for i in $(seq 40); do echo \"-- $i\" > T/A.lean; echo $i > note; \
                  sleep 0.02; done) & lake env true 2>/dev/null; echo $?; wait; echo '#eval 7' > T/A.lean; lake env lean T/A.lean 2>/dev/null";
    assert_eq!(pod.run(script), (0, "0\n7\n".into()));
}

#[test]
fn strangers_and_servers_that_are_down() {
    let server = Server::start(true);
    let pod = server.pod("a");
    let (code, text) = pod.run("LBS_TOKEN=wrong lake build");
    assert!(code == 75 && text.contains("token"), "{text}");
    let (code, text) = pod.run("LBS_ADDRESS=127.0.0.1:1 LBS_WAIT_SECONDS=1 lake build");
    assert!(code == 75 && text.contains("cannot reach"), "{text}");
    let (code, text) = pod.run("lake serve");
    assert!(code == 75 && text.contains("language servers"), "{text}");
    let (code, text) = pod.run("cd /tmp && lake new thing && cat thing/lean-toolchain && cd thing && lake build");
    assert_eq!(code, 0, "{text}");
}

/// Occupies every core of the server for some seconds.
fn occupy<'a>(pod: &'a Pod, seconds: u32) -> impl FnOnce() + 'a {
    move || {
        let files: String = ('X'..='Z').map(|n| format!("import T.{n}\n")).collect();
        for n in 'X'..='Z' {
            let id = std::process::id();
            pod.write(&format!("T/{n}.lean"), &format!("-- {n}{id}\n#eval (IO.sleep {seconds}000 : IO Unit)\n"));
        }
        pod.write("T.lean", &files);
        assert_eq!(pod.run("lake build T").0, 0);
    }
}

#[test]
fn imports_replaced_while_a_compile_waits() {
    let server = Server::start(false);
    let (a, b, busy) = (server.pod("a"), server.pod("b"), server.pod("busy"));
    let olean = ".lake/build/lib/lean/T/A.olean";
    a.write("T/A.lean", "def a := 2\n");
    assert_eq!(a.run(&format!("lake build T.A && lake env cp {olean} other.olean")).0, 0);
    a.write("T/A.lean", "def a := 1\n");
    assert_eq!(a.run("lake build T.A").0, 0);
    a.write("T/B.lean", "import T.A\n#eval s!\"a is {a}\"\n");
    std::thread::scope(|s| {
        s.spawn(occupy(&busy, 6));
        std::thread::sleep(Duration::from_millis(2500));
        s.spawn(|| a.run("lake build T.B"));
        std::thread::sleep(Duration::from_millis(1500));
        // Another command in the same checkout puts something else in the place of the import.
        assert_eq!(a.run(&format!("lake env cp -f other.olean {olean}")).0, 0);
    });
    b.write("T/A.lean", "def a := 1\n");
    b.write("T/B.lean", "import T.A\n#eval s!\"a is {a}\"\n");
    let (_, text) = b.run("lake build T.B");
    assert!(text.contains("a is 1"), "{text}");
}

#[test]
fn a_command_cannot_change_shared_results() {
    let server = Server::start(false);
    let (a, b) = (server.pod("a"), server.pod("b"));
    let olean = ".lake/build/lib/lean/T/A.olean";
    let script = format!("lake build T.A && lake env sh -c 'chmod u+w {olean}; echo broken > {olean}'");
    assert_ne!(a.run(&script).0, 0, "the store is read-only");
    // It can put something of its own there.
    let script = format!("lake env sh -c 'rm {olean}; echo broken > {olean}'");
    assert_eq!(a.run(&script).0, 0);
    let (code, text) = b.run("lake build T.B");
    assert_eq!(code, 0, "{text}");
}

#[test]
fn every_build_file_is_stored_once() {
    let server = Server::start(false);
    let a = server.pod("a");
    let b = Pod { root: "/var/lib/work/b-slot1", ..server.pod("b") };
    let error = "import T.B\ntheorem wrong : a = 2 := rfl\n";
    for pod in [&a, &b] {
        assert_eq!(pod.run("lake build").0, 0);
        // At the other place, messages and paths still are those of stock Lake.
        pod.write("T/C.lean", error);
        for script in ["lake build T.C", "lake env lean T/C.lean", "lake env printenv LEAN_PATH"] {
            let (ours, stock) = (pod.run(script), pod.stock(script));
            let lines = |t: &str| {
                normal(t)
                    .into_iter()
                    .filter(|l| !l.contains("Built T.") && !l.contains("Replayed T."))
                    .collect::<Vec<_>>()
            };
            assert_eq!((ours.0, lines(&ours.1)), (stock.0, lines(&stock.1)), "{script}");
        }
    }
    // `A`, `B`, `C`, `T`, `Main` and the wrong `C`, and that file checked twice.
    assert_eq!(server.count("compiled"), 6 + 2);
    let data = fs::read_dir(&server.dir)
        .unwrap()
        .flatten()
        .find(|e| e.file_name().to_string_lossy().starts_with("data"))
        .unwrap();
    let find = |args: &str| {
        let out = Command::new("sh").arg("-c").arg(format!("find {} {args}", data.path().display())).output().unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let own = "-path '*/workspaces/*/.lake/build/*' -type f ! -name '*.hash'";
    assert_eq!(find(&format!("{own} \\( -name '*.olean*' -o -name '*.ilean' -o -name '*.c' -o -size +1000k \\)")), "");
    let setups = find(&format!("{own} -name '*.setup.json'"));
    assert!(setups.lines().all(|l| l.contains("/T/C.setup.json")), "{setups}");
}

#[test]
fn a_copied_checkout_is_another_one() {
    let server = Server::start(false);
    let a = server.pod("a");
    assert_eq!(a.run("lake build T.A").0, 0);
    let copy = server.dir.join("copy");
    assert!(Command::new("cp").arg("-a").args([&a.dir, &copy]).status().unwrap().success());
    let b = Pod { server: &server, dir: copy, root: ROOT };
    let text = |n: &str| format!("import T.A\n#eval (IO.sleep 3000 : IO Unit)\n#eval \"{n}\"\n");
    a.write("T/B.lean", "import T.A\n#eval (IO.sleep 2000 : IO Unit)\n");
    b.write("T/B.lean", "import T.A\n#eval (IO.sleep 2000 : IO Unit)\n");
    a.write("T/C.lean", &text("this is a").replace("T.A", "T.B"));
    b.write("T/C.lean", &text("this is b").replace("T.A", "T.B"));
    std::thread::scope(|s| {
        let first = s.spawn(|| a.run("lake build T.C"));
        std::thread::sleep(Duration::from_millis(1000));
        assert!(b.run("lake build T.C").1.contains("this is b"));
        assert!(first.join().unwrap().1.contains("this is a"));
    });
}

#[test]
fn two_agents_edit_the_same_file() {
    let server = Server::start(false);
    let text = |n: usize| {
        format!("import T.A\n#eval (IO.sleep 2100 : IO Unit)\n#eval s!\"top {n} {{a}}\"\n#eval s!\"end {n} {{a}}\"\n")
    };
    // In two checkouts, and twice in each, while states are saved, used and replaced.
    let pods = [server.pod("a"), server.pod("b")];
    for (i, pod) in pods.iter().enumerate() {
        pod.write("T/A.lean", &format!("def a := {i}\n"));
        assert_eq!(pod.run("lake build T.A").0, 0);
    }
    std::thread::scope(|s| {
        for (i, pod) in pods.iter().enumerate() {
            for agent in 0..2 {
                s.spawn(move || {
                    std::thread::sleep(Duration::from_millis(700 * agent as u64));
                    for round in 0..4 {
                        // Replaced in one step, as editors do.
                        let n = 100 * agent + round;
                        pod.write(&format!("next{agent}"), &text(n));
                        fs::rename(pod.dir.join(format!("next{agent}")), pod.dir.join("T/B.lean")).unwrap();
                        let (code, out) = pod.run("lake env lean T/B.lean 2>/dev/null");
                        let lines: Vec<&str> = out.lines().collect();
                        let same = lines.len() == 2 && lines[0].replace("top", "end") == lines[1];
                        assert!(code == 0 && same && lines[1].ends_with(&format!(" {i}\"")), "{code} {out}");
                    }
                });
            }
        }
    });
    // With idle cores, a state is saved in the end, and the last text is checked with it.
    server.wait_for("states_saved", 1);
    for (i, pod) in pods.iter().enumerate() {
        for last in [555, 556] {
            pod.write("T/B.lean", &text(last));
            let (_, out) = pod.run("lake env lean T/B.lean 2>/dev/null");
            assert_eq!(out, format!("\"top {last} {i}\"\n\"end {last} {i}\"\n"));
        }
    }
}

#[test]
fn a_failing_sandbox_is_not_a_result() {
    // Fails once for a compile, which is told by its output directory.
    let server = Server::start_with(false, |dir| {
        fs::create_dir(dir.join("server-bin")).unwrap();
        let mark = dir.join("failed-once");
        let script = format!(
            "#!/bin/sh\ncase \"$*\" in */lean/out*) [ -e {0} ] || {{ touch {0}; echo 'bwrap: Creating new namespace failed' >&2; exit 1; }};; esac\nexec /usr/bin/bwrap \"$@\"\n",
            mark.display()
        );
        fs::write(dir.join("server-bin/bwrap"), script).unwrap();
        assert!(Command::new("chmod").arg("+x").arg(dir.join("server-bin/bwrap")).status().unwrap().success());
    });
    let pod = server.pod("a");
    assert_ne!(pod.run("lake build T.A").0, 0);
    let (code, text) = pod.run("lake build T.A");
    assert_eq!(code, 0, "{text}");
}

#[test]
fn what_a_saved_state_depends_on() {
    let server = Server::start(false);
    let pod = server.pod("a");
    let slow = "#eval (IO.sleep 2500 : IO Unit)\n";
    // A file read by an elaborator that comes from an import.
    let load = "import Lean\nopen Lean Elab Command in\nelab \"load\" : command => do\n  logInfo (← IO.FS.readFile \"note.txt\")\n";
    pod.write("T/A.lean", load);
    pod.write("T/B.lean", &format!("import T.A\n{slow}load\n"));
    pod.write("note.txt", "one");
    assert_eq!(pod.run("lake build T.A").0, 0);
    assert!(pod.run("lake env lean T/B.lean").1.contains("one"));
    server.wait_for("states_saved", 1);
    pod.write("note.txt", "two");
    assert!(pod.run("lake env lean T/B.lean").1.contains("two"));
    server.wait_for("states_saved", 2);
    // An import found by a relative path.
    pod.write("T/A.lean", "def msg := \"old\"\n");
    pod.write("T/B.lean", &format!("import T.A\n{slow}#eval msg\n"));
    let check = "lake build T.A >/dev/null; lake env bash -c 'LEAN_PATH=.lake/build/lib/lean lean T/B.lean'";
    assert!(pod.run(check).1.contains("old"));
    std::thread::sleep(Duration::from_secs(8));
    pod.write("T/A.lean", "def msg := \"new\"\n");
    assert!(pod.run(check).1.contains("new"));
    // Memory shared by commands is not part of a state; results that may lack it are not shared.
    let counter = "import Lean\nopen Lean Elab Command\ninitialize counter : IO.Ref Nat ← IO.mkRef 0\n\
                   elab \"#bump\" : command => counter.modify (· + 1)\n\
                   elab \"#count\" : command => do logInfo m!\"count = {← counter.get}\"\n";
    let text = |end: &str| format!("import T.A\n#bump\n{slow}#count\n-- {end}\n#count\n");
    pod.write("T/A.lean", counter);
    pod.write("T/B.lean", &text("one"));
    assert_eq!(pod.run("lake build T.B").0, 0);
    pod.write("T/B.lean", &text("two"));
    let saved = server.count("states_saved");
    assert_eq!(pod.run("lake build T.B").0, 0);
    server.wait_for("states_saved", saved + 1);
    pod.write("T/B.lean", &text("three"));
    assert_eq!(pod.run("lake build T.B").0, 0);
    let other = server.pod("b");
    other.write("T/A.lean", counter);
    other.write("T/B.lean", &text("three"));
    let (_, out) = other.run("lake build T.B");
    assert!(out.contains("count = 1") && !out.contains("count = 0"), "{out}");
}

#[test]
fn nothing_blocks_a_checkout_or_the_server() {
    let server = Server::start(false);
    let pods = [server.pod("a"), server.pod("b"), server.pod("c")];
    // Programs that run as a job and call Lake themselves, as many as there are places.
    let nested = "def main : IO UInt32 := do\n  IO.sleep 1500\n  return (← (← IO.Process.spawn { cmd := \"lake\", args := #[\"build\", \"T\"] }).wait)\n";
    std::thread::scope(|s| {
        for (i, pod) in pods.iter().enumerate() {
            pod.write("gen.lean", nested);
            pod.write("T/A.lean", &format!("def a := 1\n-- {i}\n"));
            s.spawn(move || assert_eq!(pod.run("timeout 40 lake env lean --run gen.lean").0, 0));
        }
    });
    // A long check that uses a saved state, and a build of its import meanwhile.
    let pod = &pods[0];
    pod.write("T/B.lean", "import T.A\n#eval (IO.sleep 2500 : IO Unit)\n#eval a\n");
    assert_eq!(pod.run("lake build T.A && lake env lean T/B.lean").0, 0);
    server.wait_for("states_saved", 1);
    pod.write(
        "T/B.lean",
        "import T.A\n#eval (IO.sleep 2500 : IO Unit)\n#eval a\n#eval (IO.sleep 12000 : IO Unit)\n#eval a\n",
    );
    std::thread::scope(|s| {
        let check = s.spawn(|| pod.run("lake env lean T/B.lean"));
        std::thread::sleep(Duration::from_millis(3000));
        pod.write("T/A.lean", "def a := 7\n");
        let start = Instant::now();
        assert_eq!(pod.run("lake build T.A").0, 0);
        assert!(start.elapsed() < Duration::from_secs(6), "{:?}", start.elapsed());
        // It goes on with the imports it began with.
        assert_eq!(check.join().unwrap(), (0, "1\n1\n".into()));
    });
    assert_eq!(server.count("resumed"), 1);
    // Nothing is left of commands that are over.
    let open = || {
        let count = |what: &str| fs::read_dir(format!("/proc/{}/{what}", server.child.id())).unwrap().count();
        (count("task"), count("fd"))
    };
    std::thread::sleep(Duration::from_millis(500));
    let before = open();
    assert_eq!(pod.run("for i in $(seq 15); do lake env true || exit 1; done").0, 0);
    std::thread::sleep(Duration::from_secs(1));
    let after = open();
    // Each connection also has a thread that sleeps until its next ping.
    assert!(after.1 <= before.1 + 5 && after.0 <= before.0 + 25, "{before:?} {after:?}");
    std::thread::sleep(Duration::from_secs(10));
    assert!(open().0 <= before.0 + 3, "{before:?} {:?}", open());
    // A client that goes away although nobody reads its input.
    let (code, _) = pod.run("head -c 5000000 /dev/zero | timeout 2 lake env sleep 7391");
    assert_eq!(code, 124);
    let until = Instant::now() + Duration::from_secs(5);
    while server.processes("sleep 7391") > 0 {
        assert!(Instant::now() < until, "still running");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn files_change_places() {
    let server = Server::start(false);
    let pod = server.pod("a");
    let read = |p: &str| fs::read_to_string(pod.dir.join(p)).unwrap_or_default();
    // A file becomes a directory, a large file comes along, and the other way round.
    pod.write("New", "");
    let script =
        "lake env sh -c 'rm New; mkdir New; echo x > New/a; head -c 90000000 /dev/urandom > big; echo y > small'";
    let (code, text) = pod.run(&format!("{script}; sha256sum < big > here; lake env sha256sum big"));
    assert_eq!((code, read("New/a"), read("small")), (0, "x\n".into(), "y\n".into()), "{text}");
    assert!(text.starts_with(read("here").split(' ').next().unwrap()), "{text}");
    assert_eq!(
        pod.run("rm big; mkdir -p d/e; echo > d/e/x; lake env true; rm -r d; echo f > d; lake env cat d").1,
        "f\n"
    );
    // Full directories become files or links.
    assert_eq!(pod.run("rm -f d; mkdir -p d/e g m/n; echo > d/e/x; echo > g/x; lake env true").0, 0);
    let (code, text) = pod.run("lake env sh -c 'rm -r d g m; echo f > d; ln -s h g; echo f > m'; lake env cat d m");
    assert_eq!((code, text.as_str(), read("d"), read("m")), (0, "f\nf\n", "f\n".into(), "f\n".into()));
    assert_eq!(fs::read_link(pod.dir.join("g")).unwrap(), Path::new("h"));
    // Copies of build files, which the pod does not see, are not in the way.
    let copy = "lake build T.A; lake env cp -r .lake/build/lib/lean/T copy; rm -rf copy; echo mine > copy";
    assert!(pod.run(&format!("{copy}; lake env cat copy")).1.ends_with("mine\n"));
    // A link in the pod is not followed out of the project.
    let script = "mkdir /tmp/outside; ln -s /tmp/outside data; lake env sh -c 'rm data; mkdir data; echo x > data/x'; ls /tmp/outside";
    assert_eq!(pod.run(script), (0, String::new()));
    assert_eq!(read("data/x"), "x\n");
    // Directories nobody may enter.
    assert_eq!(pod.run("lake env sh -c 'mkdir q; chmod 0 q'; lake env true && lake env true").0, 0);
    // Another command ends while one is still writing.
    let write = "lake env sh -c 'echo first > out; sleep 3; echo second >> out'";
    let (code, text) = pod.run(&format!("({write}) & sleep 1.5; lake env true; wait"));
    assert_eq!((code, read("out")), (0, "first\nsecond\n".into()), "{text}");
}

#[test]
fn files_of_a_command_reach_the_checkout_whoever_is_told() {
    let server = Server::start(false);
    let pod = server.pod("a");
    assert_eq!(pod.run("lake env true").0, 0);
    let has = |p: &str| pod.dir.join(p).exists();
    // The other command's client is stopped while it receives them.
    let write = "lake env sh -c 'echo x > small; head -c 400000000 /dev/zero > large; sleep 9'";
    let (code, text) = pod.run(&format!("({write}) & sleep 4; timeout 1.5 lake env true; wait %1"));
    assert_eq!((code, has("small")), (0, true), "{text}");
    assert_eq!(fs::metadata(pod.dir.join("large")).unwrap().len(), 400_000_000);
    pod.run("rm large");
    // Or its output is closed.
    let script = "for t in 1 2 3 4 5 6; do (lake env sh -c \"echo > o$t; sleep 1.2\") & sleep 0.6; \
                  lake env seq 3000 2>/dev/null | sh -c 'exec <&-; sleep 1'; wait; ls o$t; done";
    assert_eq!(pod.run(script).1.lines().count(), 6);
    // One that waits for its output to be read keeps nobody.
    let script = "(lake env sh -c 'echo 1 > p; seq 200000' | (sleep 8; wc -l > lines)) & sleep 2; \
                  timeout 5 lake env sh -c 'echo 2 > q'; echo $?; wait; cat p q lines";
    let (_, text) = pod.run(script);
    assert_eq!(text, "0\n1\n2\n200000\n");
}

#[test]
fn a_file_that_is_still_written_stays_whole() {
    let server = Server::start(false);
    let pod = server.pod("a");
    // Looking at this many files takes long enough for others to be faster.
    let many = "for i in $(seq 60); do mkdir -p data/$i; for j in $(seq 100); do echo $j > data/$i/$j; done; done";
    assert_eq!(pod.run(&format!("{many}; lake env true")).0, 0);
    // The checkout has a version whose arrival was never confirmed.
    // The longer name is sent first, and its client is killed while it receives the other one.
    let write =
        "lake env sh -c 'echo first > written; head -c 400000000 /dev/zero > z; sleep 12; echo second >> written'";
    let kill = "lake env true & c=$!; until [ -e written ]; do sleep 0.02; done; kill -9 $c; cat written; ls z";
    let (_, text) =
        pod.run(&format!("{write} & w=$!; sleep 5; {kill}; wait $w; rm z; cat written; lake env cat written"));
    assert!(text.contains("cannot access 'z'") && text.starts_with("first\nfirst\nsecond\nfirst\nsecond\n"), "{text}");
    // The same, but then the user changes the files and goes back to what was sent. The command must
    // see that, and at the end nothing may come back.
    assert_eq!(pod.run("echo v0 > setting; echo > extra-file; lake env true").0, 0);
    let write = "lake env sh -c 'echo v1 > setting; rm extra-file; head -c 400000000 /dev/zero > z; sleep 16'";
    let kill = "lake env true & c=$!; until grep -q v1 setting; do sleep 0.02; done; kill -9 $c";
    let show = "timeout 1.5 lake env sh -c 'cat setting; ls extra-file 2>/dev/null; sleep 9'";
    let edits = format!("echo v3 > setting; echo new > extra-file; {show}; echo v1 > setting; rm extra-file; {show}");
    let (_, text) = pod.run(&format!(
        "{write} & w=$!; sleep 5; {{ {kill}; }} 2>/dev/null; {edits}; wait $w; cat setting; ls extra-file 2>/dev/null; rm -f z"
    ));
    let lines: Vec<_> = text.lines().filter(|l| !l.contains("Killed")).collect();
    assert_eq!(lines, ["v3", "extra-file", "v1", "v1"], "{text}");
    // Short commands beside one that writes.
    let write = "lake env bash -c 'for k in $(seq 60); do echo $k >> log; sleep 0.2; done'";
    let beside = "for s in 1 2 3; do (while kill -0 $w 2>/dev/null; do lake env true; done) & done";
    let (_, text) = pod.run(&format!("{write} & w=$!; {beside}; wait; wc -l < log; lake env wc -l log"));
    assert_eq!(text, "60\n60 log\n");
    // A command whose output nobody reads any more ends as usual, and keeps what it wrote.
    let script =
        "lake env sh -c 'echo r > f; seq 2000000 && echo > g; echo s > h' 2>/dev/null | head -1; cat f h; ls g 2>&1";
    assert_eq!(pod.run(script), pod.stock(script));
    assert_eq!(pod.run("cat f h").1, "r\ns\n");
    // Also with a large input that it does not read, and if only stderr is written to.
    let script = "head -c 20000000 /dev/zero > in; timeout 20 lake env sh -c 'echo r > f2; seq 2000000' < in 2>/dev/null | head -1";
    assert_eq!(
        pod.run(&format!("{script}; echo ${{PIPESTATUS[0]}}; cat f2; rm in")).1.replace("141", "1"),
        "1\n1\nr\n"
    );
    let (_, text) = pod.run("timeout 20 lake env sh -c 'yes >&2' 2>&1 | head -1; echo ${PIPESTATUS[0]}");
    assert!(text.starts_with("y\n") && !text.contains("124"), "{text}");
    // A message that nobody reads does not keep the other files from arriving.
    let write = "lake env sh -c 'sleep 2; seq 3000; seq 3000 >&2; sleep 1; echo b > k; echo b > other'";
    pod.run(&format!("echo a > k; ({write} 2>&1 | head -1) & sleep 1.5; echo mine > k; wait"));
    assert_eq!(pod.run("cat k other").1, "mine\nb\n");
    // Output that could not be written is an error.
    assert_ne!(pod.run("lake env echo hi > /dev/full").0, 0);
}

#[test]
fn directories_and_links() {
    let server = Server::start(false);
    let pod = server.pod("a");
    let is_dir = |p: &str| pod.dir.join(p).is_dir();
    // Empty directories, in both directions.
    assert_eq!(pod.run("mkdir -p out/deep; lake env sh -c 'echo x > out/deep/x; mkdir -p new/er'").0, 0);
    assert_eq!(fs::read_to_string(pod.dir.join("out/deep/x")).unwrap(), "x\n");
    assert!(is_dir("new/er"));
    assert_eq!(pod.run("lake env sh -c 'rm -r out; rmdir new/er'").0, 0);
    assert!(!is_dir("out") && is_dir("new") && !is_dir("new/er"));
    assert_eq!(pod.run("rmdir new; lake env ls -d new out 2>/dev/null").1, "");
    assert_eq!(pod.run("mkdir -p a/b; echo > a/b/c; lake env true; rm -r a; lake env ls -d a 2>/dev/null").1, "");
    // A build directory moved elsewhere by a command.
    let script = "rm -rf .lake; mkdir /tmp/y; ln -s /tmp/y .lake";
    pod.run(&format!("lake env bash -c '{script}'"));
    assert_eq!(pod.run("lake build T.A").0, 0);
    // Files that the same command changed before a check with a saved state.
    let load = "import Lean\nopen Lean Elab Command in\nelab \"load\" : command => do\n  logInfo (← IO.FS.readFile \"note.txt\")\n";
    pod.write("T/A.lean", load);
    pod.write("T/B.lean", "import T.A\n#eval (IO.sleep 2500 : IO Unit)\nload\n");
    pod.write("note.txt", "one");
    assert!(pod.run("lake build T.A > /dev/null; lake env lean T/B.lean").1.contains("one"));
    server.wait_for("states_saved", 1);
    let (_, text) = pod.run("lake env bash -c 'echo -n two > note.txt; lean T/B.lean'");
    assert!(text.contains("two"), "{text}");
    // A build directory with another name: nothing in it is a link into the store for the pod.
    let other = server.pod("b");
    let config = fs::read_to_string(other.dir.join("lakefile.toml")).unwrap();
    other.write("lakefile.toml", &format!("buildDir = \"made\"\n{config}"));
    assert_eq!(other.run("lake build T").0, 0);
    let (code, text) = other.run("find . -xtype l; lake env lean T/B.lean; lake build --no-build T");
    assert!(code == 0 && !text.contains("made/"), "{text}");
}

#[test]
fn programs_ask_git_for_the_tracked_files() {
    let server = Server::start(false);
    let pod = server.pod("a");
    let git = |script: &str| {
        let who = "export GIT_AUTHOR_NAME=a GIT_AUTHOR_EMAIL=a GIT_COMMITTER_NAME=a GIT_COMMITTER_EMAIL=a";
        let (code, text) = pod.run(&format!("{who}; {script}"));
        assert_eq!(code, 0, "{text}");
        text
    };
    let files = "lake env git ls-files 'T/*.lean'";
    assert_ne!(pod.run(files).0, 0);
    // A link in the place of the repository, left by a command from before there was one.
    git("lake env sh -c 'mkdir /tmp/x; ln -s /tmp/x .git'; test ! -e .git");
    git("git init -q; git add T/A.lean; git config http.extraHeader hidden");
    assert_eq!(git(files), "T/A.lean\n");
    assert_ne!(pod.run("lake env git rev-parse --verify -q HEAD").0, 0);
    git("git add T; git commit -qm one");
    assert_eq!(git(files), "T/A.lean\nT/B.lean\nT/C.lean\n");
    assert_eq!(git("lake env git rev-parse HEAD --show-toplevel"), git("git rev-parse HEAD --show-toplevel"));
    assert_eq!(git("echo > T/New.lean; lake env git ls-files -o T"), "T/New.lean\n");
    assert_eq!(git("echo >> T/A.lean; lake env git ls-files -m T"), "T/A.lean\n");
    // The configuration stays in the pod, and the repository is not the command's to change.
    assert!(!git("lake env sh -c 'cat .git/config; git config -l' 2>&1 || true").contains("hidden"));
    let before = git("git ls-files -s; git config -l; ls .git");
    assert_ne!(pod.run("lake env git add T/New.lean").0, 0);
    assert_ne!(pod.run("lake env rm -rf .git").0, 0);
    assert_eq!(git("git ls-files -s; git config -l; ls .git"), before);
    // A worktree, and a project that is not at the top of its repository.
    git("git worktree add -q sub/tree; cd sub/tree; cp ../../lean-toolchain ../../lakefile.toml .; git rm -q T/B.lean; lake env true");
    assert_eq!(git(&format!("cd sub/tree; {files}")), "T/A.lean\nT/C.lean\n");
    git("mkdir -p sub/own/T; cd sub/own; cp ../../lean-toolchain ../../lakefile.toml .; echo > T/Z.lean; git add T; lake env true");
    assert_eq!(git(&format!("cd sub/own; {files}")), "T/Z.lean\n");
    // Started from where the stand-in has nothing.
    git("cd .git/hooks; lake env true");
    git("rm -rf .git");
    assert_ne!(pod.run(files).0, 0);
    let (code, text) = pod.run("git init -q --object-format=sha256; git add T; lake env true");
    assert!(code == 0 && !text.contains("Git"), "{text}");
    // Out of order, with which Git would be busy for long.
    git("rm -rf .git; mkdir -p bin");
    let list = "printf '100644 %040d 0\\tb\\000100644 %040d 0\\ta\\000' 1 1";
    pod.write("bin/git", &format!("#!/bin/sh\ncase \"$*\" in *ls-files*) {list};; *) exit 1;; esac\n"));
    let (code, text) = pod.run("chmod +x bin/git; PATH=$PWD/bin:$PATH lake env true");
    assert!(code == 0 && text.contains("not in order"), "{text}");
}

#[test]
fn a_saved_state_knows_the_tracked_files() {
    let server = Server::start(false);
    let pod = server.pod("a");
    pod.write(
        "T/A.lean",
        "import Lean\nopen Lean Elab Command in\nelab \"tracked\" : command => do\n  \
         let o ← IO.Process.output { cmd := \"git\", args := #[\"ls-files\", \"T\"] }\n  logInfo o.stdout\n",
    );
    pod.write("T/B.lean", "import T.A\n#eval (IO.sleep 2500 : IO Unit)\ntracked\n");
    let check = "lake env lean T/B.lean";
    let (code, text) = pod.run(&format!("git init -q; git add T/A.lean; lake build T.A; {check}"));
    assert!(code == 0 && text.contains("T/A.lean") && !text.contains("T/C.lean"), "{text}");
    server.wait_for("states_saved", 1);
    let (_, text) = pod.run(&format!("echo '#eval 1' >> T/B.lean; {check}"));
    assert!(text.contains("T/A.lean"), "{text}");
    assert_eq!(server.count("resumed"), 1);
    let (_, text) = pod.run(&format!("git add T/C.lean; {check}"));
    assert!(text.contains("T/C.lean"), "{text}");
    assert_eq!(server.count("resumed"), 1);
    // A module that asks while it is built.
    let ask =
        "import Lean\nrun_cmd do\n  let o ← IO.Process.output { cmd := \"git\", args := #[\"ls-files\", \"T\"] }\n  \
               Lean.logInfo o.stdout\n";
    pod.write("T/D.lean", ask);
    let (code, text) = pod.run("lake build T.D");
    assert!(code == 0 && text.contains("T/C.lean"), "{text}");
}

/// 500 MB for all compiles together, and more for one alone.
fn little_memory(alone: u32) -> impl Fn(&Path) {
    move |dir: &Path| {
        let file = dir.join("config.toml");
        let config = fs::read_to_string(&file).unwrap();
        let limits = format!("memory_mb = 500\nalone_memory_mb = {alone}\ndefault_job_memory_mb = 100");
        fs::write(file, config.replace("memory_mb = 6000", &limits)).unwrap();
    }
}

#[test]
fn a_file_may_use_more_memory_alone() {
    // About 800 MB for a while.
    let large = "def fill : IO Unit := do\n  let r ← IO.mkRef (Array.replicate 100000000 (← IO.monoMsNow))\n  \
                 IO.sleep 1500\n  IO.println (← r.get).size\n#eval fill\n";
    let server = Server::start_with(false, little_memory(2000));
    let pod = server.pod("a");
    // Next to another one it is too much, and comes to its end afterwards.
    pod.write("T/A.lean", large);
    pod.write("T/D.lean", "#eval (IO.sleep 4000 : IO Unit)\n");
    let (code, text) = pod.run("lake build T.D T.A");
    assert!(code == 0 && text.contains("100000000"), "{text}");
    // Saving states in the background may be stopped too, which costs nobody anything.
    let stops = |server: &Server| server.log().matches("stopping build:").count();
    let before = stops(&server);
    assert!(before > 0, "{}", server.log());
    // From now on it is known to need the place for itself.
    pod.write("T/A.lean", &format!("{large}#eval 1\n"));
    pod.write("T/D.lean", "#eval (IO.sleep 3000 : IO Unit)\n");
    let (code, text) = pod.run("lake build T.D T.A && lake env lean T/A.lean");
    assert!(code == 0 && text.matches("100000000").count() == 2, "{text}");
    assert_eq!(stops(&server), before, "{}", server.log());
    // Beyond the limit for one alone, trying again would not help.
    let server = Server::start_with(false, little_memory(600));
    let pod = server.pod("a");
    pod.write("T/A.lean", large);
    for script in ["lake build T.A", "lake env lean T/A.lean"] {
        let (code, text) = pod.run(script);
        assert!(code != 0 && text.contains("this file alone needs more memory"), "{text}");
    }
    assert_eq!(stops(&server), 1, "{}", server.log());
}

#[test]
fn a_small_file_next_to_one_whose_memory_goes_up_and_down() {
    let server = Server::start_with(false, little_memory(1000));
    let pod = server.pod("a");
    let waves =
        "for i in 1 2 3 4 5 6; do sleep 2; (head -c 600000000 /dev/zero; sleep 1) | tail -n 1 > /dev/null; done";
    let large = format!(
        "#eval show IO Unit from do\n  let o ← IO.Process.output {{ cmd := \"sh\", args := #[\"-c\", \"{waves}\"] }}\n  \
         IO.println o.exitCode\n"
    );
    pod.write("T/A.lean", &(large + &"-- weight\n".repeat(2000)));
    pod.write("T/E.lean", "#eval (IO.sleep 1000 : IO Unit)\n");
    pod.write("T/D.lean", "import T.E\n#eval (IO.sleep 4000 : IO Unit)\n");
    let (code, text) = pod.run("lake build T.A T.D");
    assert_eq!(code, 0, "{text}{}", server.log());
}

#[test]
fn a_resumed_check_says_that_it_is_too_large() {
    let server = Server::start_with(false, little_memory(600));
    let pod = server.pod("a");
    let start = "#eval (IO.sleep 2500 : IO Unit)\n";
    pod.write("T/A.lean", start);
    assert_eq!(pod.run("lake env lean T/A.lean").0, 0);
    server.wait_for("states_saved", 1);
    let fill = "def fill : IO Unit := do\n  let r ← IO.mkRef (Array.replicate 100000000 (← IO.monoMsNow))\n  \
                IO.sleep 1500\n  IO.println (← r.get).size\n#eval fill\n";
    pod.write("T/A.lean", &format!("{start}{fill}"));
    let (code, text) = pod.run("lake env lean T/A.lean");
    assert!(code != 0 && text.contains("this file alone needs more memory"), "{text}");
    assert_eq!(server.count("resumed"), 1);
}

#[test]
fn a_setup_file_may_still_be_written() {
    let server = Server::start(false);
    let pod = server.pod("a");
    // As when another `lake build` in this checkout has just begun to write it.
    let script = "lake build T.A > /dev/null; s=$(find .lake/build -name \"A.setup.json\"); cp $s /tmp/whole; \
                  (sleep 1; cat /tmp/whole > $s) & head -c 20 $s > /tmp/part; cat /tmp/part > $s; \
                  lean T/A.lean -o $PWD/.lake/A.olean --setup $s --json; code=$?; wait; exit $code";
    let (code, text) = pod.run(&format!("lake env bash -c '{script}'"));
    assert_eq!(code, 0, "{text}");
}

#[test]
fn a_setup_file_written_again_while_a_compile_waits() {
    let one_core = |dir: &Path| {
        let file = dir.join("config.toml");
        fs::write(&file, fs::read_to_string(&file).unwrap().replace("cores = 3", "cores = 1")).unwrap();
    };
    let server = Server::start_with(false, one_core);
    let pod = server.pod("a");
    // A module that may read the project's files is compiled in the checkout.
    pod.write("note.txt", "x");
    pod.write("T/A.lean", "def a := include_str \"../note.txt\"\n");
    pod.write("T/D.lean", "#eval (IO.sleep 4000 : IO Unit)\n");
    let script = "lake build T.A > /dev/null; s=$(find .lake/build -name \"A.setup.json\"); cp $s /tmp/whole; \
                  lean T/D.lean & sleep 1; lean T/A.lean -o $PWD/.lake/A.olean --setup $s --json & a=$!; sleep 1; \
                  head -c 20 /tmp/whole > $s; sleep 4; cat /tmp/whole > $s; wait $a; code=$?; wait; exit $code";
    let (code, text) = pod.run(&format!("lake env bash -c '{script}'"));
    assert_eq!(code, 0, "{text}");
}

#[test]
fn input_and_surroundings() {
    let server = Server::start(false);
    let pod = server.pod("a");
    let out = |script: &str| pod.run(&format!("{script} 2>/dev/null"));
    assert_eq!(out("lake build").0, 0);
    // Files are edited while they are sent, and the input still arrives.
    let edits = "(for i in $(seq 40); do echo \"-- $i\" > T/X.lean; sleep 0.02; done) &";
    assert_eq!(
        out(&format!("head -c 40000000 /dev/urandom > big; {edits} echo '#eval 6*7' | lake env lean --stdin")).1,
        "42\n"
    );
    assert_eq!(out("rm big; wait; printf 'T/A.lean\\nT/B.lean\\n' > list; while read f; do lake env lean $f; echo $f; done < list").1.matches("T/").count(), 2);
    assert_eq!(out("lake env /usr/bin/env true").0, 0);
    assert_eq!(out(&format!("cd / && lake -d {ROOT} build T.A")).0, 0);
    assert_eq!(out(&format!("mkdir -p /tmp/x && cd /tmp/x && lake -d {ROOT} build T.A")).0, 0);
    assert_eq!(out("LEAN_PATH=$PWD/.lake/build/lib/lean lean T/B.lean").0, 0);
    assert_eq!(out("FOO=1 LBS_ENV=BAR,FOO lake env printenv FOO").1, "1\n");
}

#[test]
fn unfinished_files_resume() {
    let server = Server::start(false);
    let pod = server.pod("a");
    // The edit is below the slow part.
    let head = "import Lean\n#eval (IO.sleep 5000 : IO Unit)\n";
    pod.write("T/A.lean", head);
    let start = Instant::now();
    assert_eq!(pod.run("lake env lean T/A.lean").0, 0);
    let whole = start.elapsed();
    let until = Instant::now() + Duration::from_secs(40);
    while server.count("states_saved") == 0 {
        assert!(Instant::now() < until, "no state was saved: {}", server.log());
        std::thread::sleep(Duration::from_millis(200));
    }
    pod.write("T/A.lean", &format!("{head}theorem last : 1 = 2 := rfl\n"));
    let start = Instant::now();
    let (code, text) = pod.run("lake env lean T/A.lean");
    assert!(code == 1 && text.contains("T/A.lean:3:"), "{text}");
    assert_eq!(server.count("resumed"), 1);
    assert!(start.elapsed() < whole / 2, "{:?} against {whole:?}", start.elapsed());
    // Another import: the state must not be used, whatever it would say.
    pod.write("T/B.lean", "import T.A\n#eval (IO.sleep 3000 : IO Unit)\n#print axioms last\n");
    pod.write("T/A.lean", "theorem last : 1 = 1 := rfl\n");
    assert_eq!(pod.run("lake build T.A && lake env lean T/B.lean").0, 0);
    let until = Instant::now() + Duration::from_secs(40);
    while server.count("states_saved") == 1 {
        assert!(Instant::now() < until, "no state was saved: {}", server.log());
        std::thread::sleep(Duration::from_millis(200));
    }
    pod.write("T/A.lean", "axiom other : 1 = 1\ntheorem last : 1 = 1 := other\n");
    let (_, text) = pod.run("lake build T.A && lake env lean T/B.lean");
    assert!(text.contains("depends on axioms: [other]"), "{text}");
    assert_eq!(server.count("resumed"), 1);
}
