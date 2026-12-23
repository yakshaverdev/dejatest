use std::ffi::OsString;
use std::fmt;
#[cfg(not(unix))]
use std::io::Read;
use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Environment variable set on child processes so nested invocations (or shims)
/// know they are already executing inside `dejatest`.
pub const ACTIVE_ENV_VAR: &str = "DEJATEST_ACTIVE";

/// Default maximum captured output size including framing overhead (16 MiB).
/// Larger outputs still stream live to the terminal, but are marked truncated
/// and skipped from caching.
pub const DEFAULT_MAX_CAPTURE_BYTES: usize = 16 * 1024 * 1024;

const READ_BUF_SIZE: usize = 8 * 1024;
const FRAME_HEADER_LEN: usize = 5;
#[cfg(unix)]
const INTERRUPTED_DRAIN_GRACE: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum StreamKind {
    Stdout = 1,
    Stderr = 2,
}

impl StreamKind {
    fn from_byte(b: u8) -> Option<Self> {
        match b {
            1 => Some(Self::Stdout),
            2 => Some(Self::Stderr),
            _ => None,
        }
    }
}

/// Ordered stream-tagged output log.
///
/// Each chunk is framed as `[stream_id: u8][len: u32 little-endian][payload]`,
/// preserving best-effort interleaved order (identical between live streaming
/// and replay) while keeping stdout and stderr faithfully separated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputLog {
    framed: Vec<u8>,
    max_bytes: usize,
    truncated: bool,
}

impl OutputLog {
    #[must_use]
    pub fn with_max_bytes(max_bytes: usize) -> Self {
        Self {
            framed: Vec::new(),
            max_bytes,
            truncated: false,
        }
    }

    pub fn push(&mut self, stream: StreamKind, data: &[u8]) {
        if data.is_empty() || self.truncated {
            return;
        }
        let needed = FRAME_HEADER_LEN.saturating_add(data.len());
        if self.framed.len().saturating_add(needed) > self.max_bytes {
            self.truncated = true;
            return;
        }
        let Ok(len) = u32::try_from(data.len()) else {
            self.truncated = true;
            return;
        };
        self.framed.push(stream as u8);
        self.framed.extend_from_slice(&len.to_le_bytes());
        self.framed.extend_from_slice(data);
    }

    #[must_use]
    pub fn is_truncated(&self) -> bool {
        self.truncated
    }

    #[must_use]
    pub fn as_framed_bytes(&self) -> &[u8] {
        &self.framed
    }

    pub fn from_framed_bytes(framed: Vec<u8>) -> io::Result<Self> {
        let mut offset = 0;
        while offset < framed.len() {
            if framed.len() - offset < FRAME_HEADER_LEN {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "truncated output frame header",
                ));
            }
            if StreamKind::from_byte(framed[offset]).is_none() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unknown output stream tag {}", framed[offset]),
                ));
            }
            let len_bytes: [u8; 4] = framed[offset + 1..offset + FRAME_HEADER_LEN]
                .try_into()
                .expect("4-byte frame length");
            let len = u32::from_le_bytes(len_bytes) as usize;
            offset += FRAME_HEADER_LEN;
            if framed.len() - offset < len {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "truncated output frame payload",
                ));
            }
            offset += len;
        }

        Ok(Self {
            framed,
            max_bytes: usize::MAX,
            truncated: false,
        })
    }

    pub fn replay(&self, mut stdout: impl Write, mut stderr: impl Write) -> io::Result<()> {
        let mut stdout_closed = false;
        let mut stderr_closed = false;
        let mut last_stream: Option<StreamKind> = None;
        let mut offset = 0;

        while offset < self.framed.len() {
            let stream = StreamKind::from_byte(self.framed[offset]).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid stream tag during replay",
                )
            })?;
            let len_bytes: [u8; 4] = self.framed[offset + 1..offset + FRAME_HEADER_LEN]
                .try_into()
                .expect("4-byte frame length");
            let len = u32::from_le_bytes(len_bytes) as usize;
            offset += FRAME_HEADER_LEN;
            let payload = &self.framed[offset..offset + len];
            offset += len;

            if last_stream.is_some_and(|prev| prev != stream) {
                match last_stream {
                    Some(StreamKind::Stdout) => {
                        flush_ignoring_broken_pipe(&mut stdout, &mut stdout_closed)?;
                    }
                    Some(StreamKind::Stderr) => {
                        flush_ignoring_broken_pipe(&mut stderr, &mut stderr_closed)?;
                    }
                    None => {}
                }
            }
            last_stream = Some(stream);

            match stream {
                StreamKind::Stdout => {
                    write_ignoring_broken_pipe(&mut stdout, payload, &mut stdout_closed)?;
                }
                StreamKind::Stderr => {
                    write_ignoring_broken_pipe(&mut stderr, payload, &mut stderr_closed)?;
                }
            }
        }

        flush_ignoring_broken_pipe(&mut stdout, &mut stdout_closed)?;
        flush_ignoring_broken_pipe(&mut stderr, &mut stderr_closed)?;
        Ok(())
    }
}

#[derive(Debug)]
pub struct RunResult {
    pub exit_code: i32,
    pub interrupted: bool,
    pub duration: Duration,
    pub output: OutputLog,
}

#[derive(Debug)]
pub enum RunError {
    EmptyCommand,
    Spawn {
        program: OsString,
        source: io::Error,
    },
    Io {
        context: &'static str,
        source: io::Error,
    },
}

impl RunError {
    /// Standard POSIX exit code for spawn/execution failures.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Spawn { source, .. } => match source.kind() {
                io::ErrorKind::NotFound => 127,
                io::ErrorKind::PermissionDenied => 126,
                _ => 1,
            },
            Self::EmptyCommand => 2,
            Self::Io { .. } => 1,
        }
    }
}

impl fmt::Display for RunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyCommand => f.write_str("cannot execute an empty command"),
            Self::Spawn { program, source } => {
                write!(f, "failed to run `{}`: {source}", program.to_string_lossy())
            }
            Self::Io { context, source } => write!(f, "{context}: {source}"),
        }
    }
}

impl std::error::Error for RunError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Spawn { source, .. } | Self::Io { source, .. } => Some(source),
            Self::EmptyCommand => None,
        }
    }
}

struct OutputCoordinator<O, E> {
    stdout: O,
    stderr: E,
    stdout_closed: bool,
    stderr_closed: bool,
    sink_error: Option<io::Error>,
    log: OutputLog,
}

impl<O: Write, E: Write> OutputCoordinator<O, E> {
    fn new(stdout: O, stderr: E, max_bytes: usize) -> Self {
        Self {
            stdout,
            stderr,
            stdout_closed: false,
            stderr_closed: false,
            sink_error: None,
            log: OutputLog::with_max_bytes(max_bytes),
        }
    }

    /// Record and emit a chunk atomically so live output and captured replay
    /// order are always identical, and sink errors never abort pipe drainage.
    fn record_and_emit(&mut self, kind: StreamKind, chunk: &[u8]) {
        self.log.push(kind, chunk);

        let (write_res, flush_res) = match kind {
            StreamKind::Stdout => (
                write_ignoring_broken_pipe(&mut self.stdout, chunk, &mut self.stdout_closed),
                flush_ignoring_broken_pipe(&mut self.stdout, &mut self.stdout_closed),
            ),
            StreamKind::Stderr => (
                write_ignoring_broken_pipe(&mut self.stderr, chunk, &mut self.stderr_closed),
                flush_ignoring_broken_pipe(&mut self.stderr, &mut self.stderr_closed),
            ),
        };

        if self.sink_error.is_none()
            && let Err(err) = write_res.and(flush_res)
        {
            self.sink_error = Some(err);
        }
    }
}

/// Execute `command` in `cwd`, streaming stdout and stderr live to the current
/// process's streams while recording ordered stream-tagged chunks.
pub fn run_command(command: &[OsString], cwd: &Path) -> Result<RunResult, RunError> {
    run_command_with_program(command, None, cwd)
}

/// Execute `command` in `cwd`, optionally overriding the executable path used
/// to spawn (used by shims so `command[0]` stays logical while spawning the
/// resolved real binary directly).
pub fn run_command_with_program(
    command: &[OsString],
    exec_program: Option<&Path>,
    cwd: &Path,
) -> Result<RunResult, RunError> {
    run_command_internal(
        command,
        exec_program,
        cwd,
        DEFAULT_MAX_CAPTURE_BYTES,
        io::stdout(),
        io::stderr(),
    )
}

/// Execute `command` with explicit output sinks and capture limit.
pub fn run_command_with_sinks<O, E>(
    command: &[OsString],
    cwd: &Path,
    max_capture_bytes: usize,
    stdout_sink: O,
    stderr_sink: E,
) -> Result<RunResult, RunError>
where
    O: Write + Send,
    E: Write + Send,
{
    run_command_internal(
        command,
        None,
        cwd,
        max_capture_bytes,
        stdout_sink,
        stderr_sink,
    )
}

fn run_command_internal<O, E>(
    command: &[OsString],
    exec_program: Option<&Path>,
    cwd: &Path,
    max_capture_bytes: usize,
    stdout_sink: O,
    stderr_sink: E,
) -> Result<RunResult, RunError>
where
    O: Write + Send,
    E: Write + Send,
{
    let Some((logical_program, args)) = command.split_first() else {
        return Err(RunError::EmptyCommand);
    };
    let spawn_program: &std::ffi::OsStr =
        exec_program.map_or(logical_program.as_os_str(), Path::as_os_str);

    let received_signal = Arc::new(AtomicUsize::new(0));
    let leader_exited = Arc::new(AtomicBool::new(false));

    // Prepare signal interception *before* spawning the child so signals arriving
    // right after spawn cannot orphan the child process.
    #[cfg(unix)]
    let (use_own_pgrp, prepared_signals, cancel_rx, cancel_tx) = {
        let fg_tty = unix_signals::in_foreground_tty();
        let prepared =
            unix_signals::PreparedSignals::register(&received_signal).map_err(|source| {
                RunError::Io {
                    context: "failed to register signal handlers",
                    source,
                }
            })?;
        let (rx, tx) = rustix::pipe::pipe().map_err(|err| RunError::Io {
            context: "failed to create drain cancel pipe",
            source: io::Error::from(err),
        })?;
        (!fg_tty, prepared, rx, tx)
    };

    let started = Instant::now();
    let mut cmd = Command::new(spawn_program);
    cmd.args(args)
        .current_dir(cwd)
        .env(ACTIVE_ENV_VAR, "1")
        .env_remove("DEJATEST_SHIM_VISITED")
        .env_remove("DEJATEST_SHIM_DEPTH")
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(unix)]
    if use_own_pgrp {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = cmd.spawn().map_err(|source| RunError::Spawn {
        program: logical_program.clone(),
        source,
    })?;

    let child_stdout = child.stdout.take().expect("stdout was piped");
    let child_stderr = child.stderr.take().expect("stderr was piped");
    let child_pid = child.id();

    #[cfg(unix)]
    let signal_guard =
        prepared_signals.start_forwarder(child_pid, use_own_pgrp, Arc::clone(&leader_exited));
    #[cfg(not(unix))]
    let _ = (child_pid, &leader_exited);

    let coordinator = Mutex::new(OutputCoordinator::new(
        stdout_sink,
        stderr_sink,
        max_capture_bytes,
    ));

    let status = std::thread::scope(|scope| {
        #[cfg(unix)]
        {
            drain_and_wait_unix(
                scope,
                child,
                child_stdout,
                child_stderr,
                &coordinator,
                signal_guard,
                use_own_pgrp,
                &received_signal,
                &leader_exited,
                cancel_rx,
                cancel_tx,
            )
        }
        #[cfg(not(unix))]
        {
            let out_handle =
                scope.spawn(|| pump_stream(child_stdout, StreamKind::Stdout, &coordinator));
            let err_handle =
                scope.spawn(|| pump_stream(child_stderr, StreamKind::Stderr, &coordinator));
            let out_res = out_handle.join().expect("stdout pump thread panicked");
            let err_res = err_handle.join().expect("stderr pump thread panicked");
            finalize_wait(child, out_res, err_res)
        }
    })?;

    let coord = coordinator.into_inner().expect("output mutex poisoned");
    if let Some(source) = coord.sink_error {
        return Err(RunError::Io {
            context: "failed writing child output",
            source,
        });
    }

    let duration = started.elapsed();
    let forwarded_sig = i32::try_from(received_signal.load(Ordering::Acquire)).unwrap_or(0);
    let (exit_code, interrupted) = classify_exit(status, forwarded_sig);

    Ok(RunResult {
        exit_code,
        interrupted,
        duration,
        output: coord.log,
    })
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn drain_and_wait_unix<'scope, O: Write + Send, E: Write + Send>(
    scope: &'scope std::thread::Scope<'scope, '_>,
    child: std::process::Child,
    child_stdout: std::process::ChildStdout,
    child_stderr: std::process::ChildStderr,
    coordinator: &'scope Mutex<OutputCoordinator<O, E>>,
    signal_guard: unix_signals::SignalGuard,
    use_own_pgrp: bool,
    received_signal: &AtomicUsize,
    leader_exited: &AtomicBool,
    cancel_rx: std::os::fd::OwnedFd,
    cancel_tx: std::os::fd::OwnedFd,
) -> Result<std::process::ExitStatus, RunError> {
    let child_pid = child.id();
    let cancel_rx = Arc::new(cancel_rx);
    let out_cancel = Arc::clone(&cancel_rx);
    let err_cancel = Arc::clone(&cancel_rx);

    let out_handle = scope.spawn(move || {
        unix_signals::pump_stream_cancellable(
            child_stdout,
            &out_cancel,
            StreamKind::Stdout,
            coordinator,
        )
    });
    let err_handle = scope.spawn(move || {
        unix_signals::pump_stream_cancellable(
            child_stderr,
            &err_cancel,
            StreamKind::Stderr,
            coordinator,
        )
    });

    // Wait without reaping first so the leader PID and PGID stay reserved
    // while forwarding remains active.
    unix_signals::wait_without_reaping(child_pid);
    leader_exited.store(true, Ordering::Release);

    let out_res;
    let err_res;
    if received_signal.load(Ordering::Acquire) != 0 {
        let done = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let timer_done = Arc::clone(&done);
        let timer = scope.spawn(move || {
            let (lock, cvar) = &*timer_done;
            let guard = lock.lock().expect("drain timer poisoned");
            let _ = cvar.wait_timeout_while(guard, INTERRUPTED_DRAIN_GRACE, |d| !*d);
            drop(cancel_tx);
        });

        out_res = out_handle.join().expect("stdout pump thread panicked");
        err_res = err_handle.join().expect("stderr pump thread panicked");
        {
            let (lock, cvar) = &*done;
            *lock.lock().expect("drain timer poisoned") = true;
            cvar.notify_one();
        }
        let _ = timer.join();
        drop(signal_guard);
    } else if use_own_pgrp {
        out_res = out_handle.join().expect("stdout pump thread panicked");
        err_res = err_handle.join().expect("stderr pump thread panicked");
        drop(signal_guard);
        drop(cancel_tx);
    } else {
        drop(signal_guard);
        out_res = out_handle.join().expect("stdout pump thread panicked");
        err_res = err_handle.join().expect("stderr pump thread panicked");
        drop(cancel_tx);
    }

    finalize_wait(child, out_res, err_res)
}

fn finalize_wait(
    mut child: std::process::Child,
    out_res: io::Result<()>,
    err_res: io::Result<()>,
) -> Result<std::process::ExitStatus, RunError> {
    let status = child.wait().map_err(|source| RunError::Io {
        context: "failed waiting for child process",
        source,
    })?;
    out_res.map_err(|source| RunError::Io {
        context: "failed reading child stdout",
        source,
    })?;
    err_res.map_err(|source| RunError::Io {
        context: "failed reading child stderr",
        source,
    })?;
    Ok(status)
}

#[cfg(not(unix))]
fn pump_stream<R: Read, O: Write, E: Write>(
    mut reader: R,
    kind: StreamKind,
    coordinator: &Mutex<OutputCoordinator<O, E>>,
) -> io::Result<()> {
    let mut buf = [0u8; READ_BUF_SIZE];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                coordinator
                    .lock()
                    .expect("output mutex poisoned")
                    .record_and_emit(kind, &buf[..n]);
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn write_ignoring_broken_pipe(
    sink: &mut impl Write,
    data: &[u8],
    closed: &mut bool,
) -> io::Result<()> {
    if *closed {
        return Ok(());
    }
    match sink.write_all(data) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => {
            *closed = true;
            Ok(())
        }
        Err(err) => Err(err),
    }
}

fn flush_ignoring_broken_pipe(sink: &mut impl Write, closed: &mut bool) -> io::Result<()> {
    if *closed {
        return Ok(());
    }
    match sink.flush() {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => {
            *closed = true;
            Ok(())
        }
        Err(err) => Err(err),
    }
}

fn classify_exit(status: std::process::ExitStatus, forwarded_sig: i32) -> (i32, bool) {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;

        if let Some(sig) = status.signal() {
            // Only interruption signals prevent caching; deterministic crashes
            // like SIGSEGV are real failures.
            let is_interrupt = matches!(
                sig,
                signal_hook::consts::signal::SIGHUP
                    | signal_hook::consts::signal::SIGINT
                    | signal_hook::consts::signal::SIGKILL
                    | signal_hook::consts::signal::SIGTERM
            );
            return (128 + sig, is_interrupt || forwarded_sig != 0);
        }
        if forwarded_sig != 0 {
            let code = status.code().unwrap_or(128 + forwarded_sig);
            return (code, true);
        }
        (status.code().unwrap_or(1), false)
    }
    #[cfg(not(unix))]
    {
        let _ = forwarded_sig;
        (status.code().unwrap_or(1), false)
    }
}

#[cfg(unix)]
mod unix_signals {
    use std::io::{self, Read, Write};
    use std::os::fd::{AsFd, OwnedFd};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::thread::JoinHandle;

    use rustix::event::{PollFd, PollFlags, poll};
    use rustix::process::{
        Pid, Signal, WaitId, WaitIdOptions, getpgrp, kill_process, kill_process_group, waitid,
    };
    use rustix::termios::tcgetpgrp;
    use signal_hook::SigId;
    use signal_hook::consts::signal::{SIGHUP, SIGINT, SIGTERM};
    use signal_hook::iterator::exfiltrator::WithOrigin;
    use signal_hook::iterator::{Handle, SignalsInfo};
    use signal_hook::low_level::siginfo::Cause;

    use super::{OutputCoordinator, READ_BUF_SIZE, StreamKind};

    const HANDLED_SIGNALS: [i32; 3] = [SIGHUP, SIGINT, SIGTERM];

    struct DefaultSignalState {
        restore_default: Arc<AtomicBool>,
        active_runs: Mutex<usize>,
    }

    fn default_signal_state() -> io::Result<&'static DefaultSignalState> {
        static STATE: OnceLock<Result<DefaultSignalState, String>> = OnceLock::new();
        let res = STATE.get_or_init(|| {
            let restore_default = Arc::new(AtomicBool::new(true));
            for sig in HANDLED_SIGNALS {
                signal_hook::flag::register_conditional_default(sig, Arc::clone(&restore_default))
                    .map_err(|e| e.to_string())?;
            }
            Ok(DefaultSignalState {
                restore_default,
                active_runs: Mutex::new(0),
            })
        });
        res.as_ref().map_err(|msg| io::Error::other(msg.clone()))
    }

    fn acquire_active(state: &DefaultSignalState) {
        let mut count = state.active_runs.lock().expect("signal state poisoned");
        *count += 1;
        state.restore_default.store(false, Ordering::SeqCst);
    }

    fn release_active(state: &DefaultSignalState) {
        let mut count = state.active_runs.lock().expect("signal state poisoned");
        *count = count.saturating_sub(1);
        if *count == 0 {
            state.restore_default.store(true, Ordering::SeqCst);
        }
    }

    pub fn in_foreground_tty() -> bool {
        let pgrp = getpgrp();
        tcgetpgrp(io::stdin()).is_ok_and(|fg| fg == pgrp)
            || tcgetpgrp(io::stdout()).is_ok_and(|fg| fg == pgrp)
            || tcgetpgrp(io::stderr()).is_ok_and(|fg| fg == pgrp)
    }

    pub fn wait_without_reaping(child_pid: u32) {
        let Some(pid) = i32::try_from(child_pid).ok().and_then(Pid::from_raw) else {
            return;
        };
        let opts = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
        while let Err(rustix::io::Errno::INTR) = waitid(WaitId::Pid(pid), opts) {}
    }

    pub fn pump_stream_cancellable<R, O, E>(
        mut reader: R,
        cancel_rx: &OwnedFd,
        kind: StreamKind,
        coordinator: &Mutex<OutputCoordinator<O, E>>,
    ) -> io::Result<()>
    where
        R: Read + AsFd,
        O: Write,
        E: Write,
    {
        let mut buf = [0u8; READ_BUF_SIZE];
        loop {
            let mut fds = [
                PollFd::new(&reader, PollFlags::IN),
                PollFd::new(cancel_rx, PollFlags::IN),
            ];
            match poll(&mut fds, None) {
                Ok(_) => {}
                Err(rustix::io::Errno::INTR) => continue,
                Err(err) => return Err(io::Error::from(err)),
            }

            let reader_ready = fds[0]
                .revents()
                .intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR);
            let cancelled = fds[1]
                .revents()
                .intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR);

            if reader_ready {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        coordinator
                            .lock()
                            .expect("output mutex poisoned")
                            .record_and_emit(kind, &buf[..n]);
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                    Err(err) => return Err(err),
                }
            } else if cancelled {
                break;
            }
        }
        Ok(())
    }

    pub struct PreparedSignals {
        signals: Option<SignalsInfo<WithOrigin>>,
        flag_ids: Vec<SigId>,
        state: &'static DefaultSignalState,
    }

    impl PreparedSignals {
        pub fn register(received_signal: &Arc<AtomicUsize>) -> io::Result<Self> {
            let state = default_signal_state()?;
            acquire_active(state);

            let mut flag_ids = Vec::with_capacity(HANDLED_SIGNALS.len());
            for sig in HANDLED_SIGNALS {
                let sig_val = usize::try_from(sig).unwrap_or(1);
                match signal_hook::flag::register_usize(sig, Arc::clone(received_signal), sig_val) {
                    Ok(id) => flag_ids.push(id),
                    Err(err) => {
                        for id in flag_ids {
                            signal_hook::low_level::unregister(id);
                        }
                        release_active(state);
                        return Err(err);
                    }
                }
            }

            let signals = match SignalsInfo::<WithOrigin>::new(HANDLED_SIGNALS) {
                Ok(s) => s,
                Err(err) => {
                    for id in flag_ids {
                        signal_hook::low_level::unregister(id);
                    }
                    release_active(state);
                    return Err(err);
                }
            };

            Ok(Self {
                signals: Some(signals),
                flag_ids,
                state,
            })
        }

        pub fn start_forwarder(
            mut self,
            child_pid: u32,
            use_own_pgrp: bool,
            leader_exited: Arc<AtomicBool>,
        ) -> SignalGuard {
            let mut signals = self.signals.take().expect("signals prepared");
            let handle = signals.handle();
            let flag_ids = std::mem::take(&mut self.flag_ids);
            let state = self.state;
            let pid = i32::try_from(child_pid).ok().and_then(Pid::from_raw);

            let thread = pid.map(|pid| {
                std::thread::spawn(move || {
                    let mut drain_signals = 0u32;
                    for info in signals.forever() {
                        // In a foreground TTY, kernel-originated SIGINT (Ctrl-C)
                        // was already delivered to the entire foreground group.
                        // User-sent `kill -INT <pid>` still gets forwarded.
                        if info.signal == SIGINT
                            && !use_own_pgrp
                            && matches!(info.cause, Cause::Kernel)
                        {
                            continue;
                        }

                        let signal = match info.signal {
                            SIGHUP => Signal::HUP,
                            SIGINT => Signal::INT,
                            SIGTERM => Signal::TERM,
                            _ => continue,
                        };

                        if use_own_pgrp {
                            let target_sig = if leader_exited.load(Ordering::Acquire) {
                                drain_signals += 1;
                                if drain_signals > 1 {
                                    Signal::KILL
                                } else {
                                    signal
                                }
                            } else {
                                signal
                            };
                            let _ = kill_process_group(pid, target_sig);
                        } else {
                            let _ = kill_process(pid, signal);
                        }
                    }
                })
            });

            SignalGuard {
                handle,
                flag_ids,
                state,
                thread,
            }
        }
    }

    impl Drop for PreparedSignals {
        fn drop(&mut self) {
            let Some(signals) = self.signals.take() else {
                return;
            };
            signals.handle().close();
            for id in self.flag_ids.drain(..) {
                signal_hook::low_level::unregister(id);
            }
            release_active(self.state);
        }
    }

    pub struct SignalGuard {
        handle: Handle,
        flag_ids: Vec<SigId>,
        state: &'static DefaultSignalState,
        thread: Option<JoinHandle<()>>,
    }

    impl Drop for SignalGuard {
        fn drop(&mut self) {
            self.handle.close();
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
            for id in self.flag_ids.drain(..) {
                signal_hook::low_level::unregister(id);
            }
            release_active(self.state);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TagWriter<'a>(&'a Mutex<Vec<u8>>, u8);

    impl Write for TagWriter<'_> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let mut g = self.0.lock().unwrap();
            g.push(self.1);
            g.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct FailingWriter(io::ErrorKind);

    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(self.0, "injected write failure"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::new(self.0, "injected flush failure"))
        }
    }

    #[test]
    fn streams_capture_replay_and_interleaving() {
        let cwd = std::env::temp_dir();
        let mut live_out = Vec::new();
        let mut live_err = Vec::new();
        let cmd: Vec<OsString> = vec![
            "sh".into(),
            "-c".into(),
            "printf 'out1:%s\\n' \"$DEJATEST_ACTIVE\"; printf 'err1\\n' >&2; printf 'out2\\n'; exit 7"
                .into(),
        ];

        let res = run_command_with_sinks(
            &cmd,
            &cwd,
            DEFAULT_MAX_CAPTURE_BYTES,
            &mut live_out,
            &mut live_err,
        )
        .unwrap();

        assert_eq!(res.exit_code, 7);
        assert!(!res.interrupted);
        assert!(!res.output.is_truncated());
        assert_eq!(live_out, b"out1:1\nout2\n");
        assert_eq!(live_err, b"err1\n");

        let decoded = OutputLog::from_framed_bytes(res.output.as_framed_bytes().to_vec()).unwrap();
        let mut replay_out = Vec::new();
        let mut replay_err = Vec::new();
        decoded.replay(&mut replay_out, &mut replay_err).unwrap();
        assert_eq!(replay_out, live_out);
        assert_eq!(replay_err, live_err);

        // Interleaving order is preserved across stdout/stderr switches.
        let mut ordered = OutputLog::with_max_bytes(1024);
        ordered.push(StreamKind::Stdout, b"A");
        ordered.push(StreamKind::Stderr, b"B");
        ordered.push(StreamKind::Stdout, b"C");
        let combined = Mutex::new(Vec::<u8>::new());
        ordered
            .replay(TagWriter(&combined, b'1'), TagWriter(&combined, b'2'))
            .unwrap();
        assert_eq!(*combined.lock().unwrap(), b"1A2B1C");

        for bad in [
            vec![1u8, 0],
            vec![9u8, 0, 0, 0, 0],
            vec![1u8, 5, 0, 0, 0, b'a'],
        ] {
            assert!(OutputLog::from_framed_bytes(bad).is_err());
        }
    }

    #[test]
    fn truncation_broken_pipe_and_sink_errors() {
        let cwd = std::env::temp_dir();

        // Capture cap includes 5-byte frame headers (two 1-byte chunks need 12 bytes).
        let mut capped = OutputLog::with_max_bytes(10);
        capped.push(StreamKind::Stdout, b"a");
        assert!(!capped.is_truncated());
        capped.push(StreamKind::Stdout, b"b");
        assert!(capped.is_truncated(), "cap must account for frame headers");

        // Live streaming continues even when capture truncates.
        let mut big_out = Vec::new();
        let big_cmd: Vec<OsString> =
            vec!["sh".into(), "-c".into(), "printf '0123456789abcdef'".into()];
        let big_res = run_command_with_sinks(&big_cmd, &cwd, 12, &mut big_out, io::sink()).unwrap();
        assert_eq!(big_out, b"0123456789abcdef");
        assert!(big_res.output.is_truncated());

        // Downstream BrokenPipe still drains child cleanly and captures full output.
        let bp_cmd: Vec<OsString> = vec!["sh".into(), "-c".into(), "printf 'kept'; exit 3".into()];
        let bp_res = run_command_with_sinks(
            &bp_cmd,
            &cwd,
            1024,
            FailingWriter(io::ErrorKind::BrokenPipe),
            io::sink(),
        )
        .unwrap();
        assert_eq!(bp_res.exit_code, 3);
        let mut replayed = Vec::new();
        bp_res.output.replay(&mut replayed, io::sink()).unwrap();
        assert_eq!(replayed, b"kept");

        // Non-BrokenPipe sink error reports an Io error after child completes.
        let err = run_command_with_sinks(
            &bp_cmd,
            &cwd,
            1024,
            FailingWriter(io::ErrorKind::WriteZero),
            io::sink(),
        )
        .unwrap_err();
        assert!(matches!(err, RunError::Io { .. }));

        // Missing executable maps to POSIX exit code 127.
        let missing = run_command_with_sinks(
            &[OsString::from("dejatest-definitely-missing-bin-xyz")],
            &cwd,
            1024,
            io::sink(),
            io::sink(),
        )
        .unwrap_err();
        assert_eq!(missing.exit_code(), 127);
    }
}
