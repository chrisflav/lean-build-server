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
        let mut server = Server { child: Server::spawn(&dir), dir, address };
        server.wait();
        server
    }

    fn spawn(dir: &Path) -> Child {
        let log = fs::File::options().create(true).append(true).open(dir.join("log")).unwrap();
        Command::new(PROGRAM).arg("serve").arg(dir.join("config.toml")).stderr(log).spawn().unwrap()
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
    let last = 555;
    for (i, pod) in pods.iter().enumerate() {
        pod.write("T/B.lean", &text(last));
        let (_, out) = pod.run("lake env lean T/B.lean 2>/dev/null");
        assert_eq!(out, format!("\"top {last} {i}\"\n\"end {last} {i}\"\n"));
    }
    assert!(server.count("states_saved") > 0 && server.count("resumed") > 0, "states were not exercised");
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
