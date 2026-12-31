use std::fs::{self, File};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(10);

struct Session {
    dir: PathBuf,
    bus: Child,
    watcher: Child,
}

impl Session {
    fn start(test: &str) -> Session {
        let dir =
            std::env::temp_dir().join(format!("sni-watcher-test-{}-{test}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let socket = dir.join("bus");
        let address = format!("unix:path={}", socket.display());
        let config = dir.join("bus.conf");
        fs::write(
            &config,
            format!(
                r#"<busconfig>
  <type>session</type>
  <listen>{address}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#
            ),
        )
        .unwrap();

        let bus = Command::new("dbus-daemon")
            .arg("--nofork")
            .arg("--config-file")
            .arg(&config)
            .stdin(Stdio::null())
            .spawn()
            .expect("dbus-daemon must be installed to run this test");
        wait_until("the private bus listens", || socket.exists());

        let log = File::create(dir.join("log")).unwrap();
        let watcher = Command::new(env!("CARGO_BIN_EXE_sni-watcher"))
            .env("DBUS_SESSION_BUS_ADDRESS", &address)
            .env("XDG_RUNTIME_DIR", &dir)
            .env("RUST_LOG", "info")
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();

        let session = Session { dir, bus, watcher };
        wait_until("the watcher is ready", || session.log().contains("ready"));
        session
    }

    fn log(&self) -> String {
        fs::read_to_string(self.dir.join("log")).unwrap()
    }

    fn signal_watcher(&self, signal: &str) {
        let status = Command::new("sh")
            .arg("-c")
            .arg(format!("kill -{signal} {}", self.watcher.id()))
            .status()
            .unwrap();
        assert!(status.success());
    }

    fn watcher_exit(&mut self) -> ExitStatus {
        let mut status = None;
        wait_until("the watcher exits", || {
            status = self.watcher.try_wait().unwrap();
            status.is_some()
        });
        status.unwrap()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        for child in [&mut self.watcher, &mut self.bus] {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < DEADLINE, "timed out waiting until {what}");
        sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_lost_bus_connection_is_logged_and_exits_with_an_error() {
    let mut session = Session::start("bus-loss");
    session.bus.kill().unwrap();
    let status = session.watcher_exit();
    assert_eq!(status.code(), Some(1));
    let log = session.log();
    assert!(log.contains("lost the D-Bus connection"), "{log}");
}

#[test]
fn sigterm_exits_cleanly() {
    let mut session = Session::start("sigterm");
    session.signal_watcher("TERM");
    assert_eq!(session.watcher_exit().code(), Some(0));
}

#[test]
fn sigint_exits_cleanly() {
    let mut session = Session::start("sigint");
    session.signal_watcher("INT");
    assert_eq!(session.watcher_exit().code(), Some(0));
}
