#![cfg(unix)]

use std::ffi::OsString;
use std::io::{self, Write};
use std::os::unix::process::ExitStatusExt;
use std::process::Command;
use std::time::{Duration, Instant};

use dejatest::runner::run_command_with_sinks;
use rustix::process::{Pid, Signal, kill_process};

struct TriggerSignalOnReady {
    signal: Signal,
    sent: bool,
}

impl Write for TriggerSignalOnReady {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if !self.sent && buf.windows(5).any(|w| w == b"ready") {
            self.sent = true;
            let pid = Pid::from_raw(i32::try_from(std::process::id()).unwrap()).unwrap();
            kill_process(pid, self.signal).unwrap();
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn signals_forward_to_descendants_and_restore_default_after_run() {
    if let Ok(mode) = std::env::var("DEJATEST_SIGNAL_PROBE") {
        let cwd = std::env::temp_dir();
        let (signal, script) = match mode.as_str() {
            "term" => (Signal::TERM, "sleep 10 & echo ready; wait"),
            "hup" => (Signal::HUP, "sleep 10 & echo ready; wait"),
            "drain_term" => (Signal::TERM, "sleep 10 & echo ready; exit 0"),
            other => panic!("unknown probe mode: {other}"),
        };

        let cmd: Vec<OsString> = vec!["sh".into(), "-c".into(), script.into()];
        let started = Instant::now();
        let res = run_command_with_sinks(
            &cmd,
            &cwd,
            4096,
            TriggerSignalOnReady {
                signal,
                sent: false,
            },
            io::sink(),
        )
        .unwrap();

        assert!(res.interrupted, "mode {mode}: signal must mark interrupted");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "mode {mode}: signal must cancel descendant instead of hanging: {:?}",
            started.elapsed()
        );

        // Emit an explicit marker proving the first signal was intercepted and
        // handled cleanly before verifying post-run default termination.
        println!("probe-after-run:{mode}");
        io::stdout().flush().unwrap();

        let pid = Pid::from_raw(i32::try_from(std::process::id()).unwrap()).unwrap();
        kill_process(pid, Signal::TERM).unwrap();
        std::thread::sleep(Duration::from_secs(1));
        panic!("mode {mode}: post-run SIGTERM was ignored");
    }

    let exe = std::env::current_exe().unwrap();
    for mode in ["term", "hup", "drain_term"] {
        let out = Command::new(&exe)
            .args([
                "--exact",
                "signals_forward_to_descendants_and_restore_default_after_run",
                "--nocapture",
            ])
            .env("DEJATEST_SIGNAL_PROBE", mode)
            .output()
            .unwrap();

        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains(&format!("probe-after-run:{mode}\n")),
            "mode {mode}: probe never completed run_command; status={:?}, stdout={stdout:?}, stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            out.status.signal(),
            Some(15),
            "mode {mode}: probe should terminate on post-run SIGTERM"
        );
    }
}
