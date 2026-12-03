//! External-command supervision: no source-driven build/restart and whole-tree cleanup.
#![cfg(unix)]

mod common;

use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{NASPEED, copy_dir};

struct Session {
    child: Child,
    log: Arc<Mutex<String>>,
}

impl Session {
    fn start(workspace: &Path) -> Self {
        let mut child = Command::new(NASPEED)
            .args(["dev", "--no-tui"])
            .current_dir(workspace)
            .env("NO_COLOR", "1")
            .env("NASPEED_NO_AUTO_GC", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let log = Arc::new(Mutex::new(String::new()));
        for pipe in [
            Box::new(child.stdout.take().unwrap()) as Box<dyn Read + Send>,
            Box::new(child.stderr.take().unwrap()),
        ] {
            let log = log.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                    log.lock().unwrap().push_str(&(line + "\n"));
                }
            });
        }
        Self { child, log }
    }

    fn text(&self) -> String {
        self.log.lock().unwrap().clone()
    }

    fn wait_log(&self, needle: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !self.text().contains(needle) {
            assert!(
                Instant::now() < deadline,
                "missing {needle:?}:\n{}",
                self.text()
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn stop(&mut self) {
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.child.try_wait().unwrap().is_none() {
            assert!(
                Instant::now() < deadline,
                "ns dev did not stop:\n{}",
                self.text()
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn read_pid(path: &Path) -> i32 {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(text) = std::fs::read_to_string(path)
            && let Ok(pid) = text.trim().parse()
        {
            return pid;
        }
        assert!(
            Instant::now() < deadline,
            "missing pid file {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn pid_alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

#[test]
fn external_command_owns_reload_and_ns_owns_process_tree() {
    let root =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("dev-external-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    copy_dir(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ns_project"),
        &root,
    );
    let scripts = root.join("scripts");
    std::fs::create_dir_all(&scripts).unwrap();
    std::fs::write(
        scripts.join("run.sh"),
        "echo $$ > ../parent.pid\nsleep 30 &\necho $! > ../child.pid\necho external-ready\ntrap 'exit 0' TERM INT\nwait\n",
    )
    .unwrap();
    std::fs::write(
        root.join("ns.toml"),
        r#"[dev]
bin = "runner"
watch = ["."]
log_dir = false

[dev.apps.runner]
command = ["/bin/sh", "run.sh"]
cwd = "scripts"
reload = "external"
"#,
    )
    .unwrap();

    let mut session = Session::start(&root);
    session.wait_log("external-ready");
    session.wait_log("started runner");
    let parent = read_pid(&root.join("parent.pid"));
    let child = read_pid(&root.join("child.pid"));

    let source = root.join("apps/hello-server/src/main.rs");
    let original = std::fs::read_to_string(&source).unwrap();
    std::fs::write(&source, format!("{original}\n// watcher regression\n")).unwrap();
    std::thread::sleep(Duration::from_millis(750));
    assert!(pid_alive(parent));
    assert_eq!(
        session.text().matches("started runner").count(),
        1,
        "{}",
        session.text()
    );
    assert!(!session.text().contains("checking "), "{}", session.text());
    assert!(!session.text().contains("building "), "{}", session.text());

    session.stop();
    let deadline = Instant::now() + Duration::from_secs(5);
    while (pid_alive(parent) || pid_alive(child)) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        !pid_alive(parent),
        "external command leader survived shutdown"
    );
    assert!(
        !pid_alive(child),
        "external command descendant survived shutdown"
    );

    let _ = std::fs::remove_dir_all(root);
}
