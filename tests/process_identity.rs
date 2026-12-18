use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use wincap::process_identity::ProcessIdentity;

/// Дочерний процесс, который убивается при выходе из теста.
struct Sleeper(Child);

impl Sleeper {
    fn start() -> Sleeper {
        let child = Command::new("cmd")
            .args(["/c", "ping -n 30 127.0.0.1 >nul"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Sleeper(child)
    }
}

impl Drop for Sleeper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn own_process_is_captured_and_alive() {
    let id = ProcessIdentity::capture(std::process::id()).expect("own process");
    assert_eq!(id.pid, std::process::id());
    assert!(id.created > 0);
    assert!(id.is_alive_same());
}

#[test]
fn killed_child_is_no_longer_the_same_process() {
    let mut child = Sleeper::start();
    let id = ProcessIdentity::capture(child.0.id()).expect("child process");
    assert!(id.is_alive_same());
    child.0.kill().unwrap();
    child.0.wait().unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while id.is_alive_same() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(!id.is_alive_same());
    assert_eq!(ProcessIdentity::capture(id.pid), None);
}

#[test]
fn impossible_pid_gives_none() {
    assert_eq!(ProcessIdentity::capture(u32::MAX), None);
}
