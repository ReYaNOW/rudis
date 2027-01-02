use crate::{CURRENT_PLATFORM, PlatformKind};
use std::ffi::{OsStr, OsString};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{
    Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Output, Stdio,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const PROCESS_POLL_INTERVAL: Duration = Duration::from_millis(10);
const DROP_GRACE_PERIOD: Duration = Duration::from_millis(200);
const PIPE_READER_GRACE_PERIOD: Duration = Duration::from_secs(2);
const PROCESS_OUTPUT_CHANNEL_CAPACITY: usize = 256;
const PROCESS_OUTPUT_LINE_LIMIT: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessOutputStream {
    Stdout,
    Stderr,
}

/// A child process whose complete descendant tree is owned by Rudis.
///
/// Unix children are placed in a dedicated process group before `exec`. Windows
/// children are assigned to a Job Object configured with
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. Dropping this handle therefore cannot
/// leave helper processes or their descendants alive.
pub struct ManagedChild {
    child: Child,
    tree: ProcessTree,
    finished: bool,
}

impl ManagedChild {
    pub fn spawn(command: &mut Command) -> io::Result<Self> {
        configure_managed_command(command);
        let mut child = spawn_with_etxtbsy_retry(command)?;
        let tree = match ProcessTree::attach_std_child(&child) {
            Ok(tree) => tree,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        };
        Ok(Self {
            child,
            tree,
            finished: false,
        })
    }

    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }

    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr.take()
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        let status = self.child.try_wait()?;
        if status.is_some() {
            self.finished = true;
            self.tree.finish_after_owner_exit();
        }
        Ok(status)
    }

    pub fn wait_timeout(&mut self, timeout: Duration) -> io::Result<Option<ExitStatus>> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.try_wait()? {
                return Ok(Some(status));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            thread::sleep(
                PROCESS_POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now())),
            );
        }
    }

    pub fn terminate(&mut self, grace_period: Duration) -> io::Result<()> {
        if self.try_wait()?.is_some() {
            return Ok(());
        }

        self.tree.terminate_gracefully()?;
        if self.wait_timeout(grace_period)?.is_some() {
            return Ok(());
        }

        self.tree.terminate_forcefully()?;
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.finished = true;
        self.tree.finish_after_owner_exit();
        Ok(())
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.terminate(DROP_GRACE_PERIOD);
        }
    }
}

/// Owns the OS primitive used to terminate a complete process tree.
pub struct ProcessTree {
    #[cfg(unix)]
    process_group: i32,
    #[cfg(windows)]
    job: windows_sys::Win32::Foundation::HANDLE,
    #[cfg(not(any(unix, windows)))]
    process_id: u32,
    active: bool,
}

// A Windows HANDLE is an owned kernel handle. Moving the owner to another
// thread is safe; all access is serialized by the containing process handle.
#[cfg(windows)]
unsafe impl Send for ProcessTree {}

impl ProcessTree {
    fn attach_std_child(child: &Child) -> io::Result<Self> {
        Self::attach_process_id(child.id())
    }

    pub fn attach_process_id(process_id: u32) -> io::Result<Self> {
        #[cfg(unix)]
        {
            let process_group = i32::try_from(process_id)
                .map_err(|_| io::Error::other("process id does not fit in pid_t"))?;
            Ok(Self {
                process_group,
                active: true,
            })
        }

        #[cfg(windows)]
        {
            windows_process_tree(process_id)
        }

        #[cfg(not(any(unix, windows)))]
        {
            Ok(Self {
                process_id,
                active: true,
            })
        }
    }

    fn terminate(&self, force: bool) -> io::Result<()> {
        if !self.active {
            return Ok(());
        }
        #[cfg(unix)]
        {
            let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
            signal_process_group(self.process_group, signal)
        }

        #[cfg(windows)]
        {
            let _ = force;
            terminate_windows_job(self.job, 1)
        }

        #[cfg(not(any(unix, windows)))]
        {
            let _ = (self.process_id, force);
            Ok(())
        }
    }

    pub fn terminate_gracefully(&self) -> io::Result<()> {
        self.terminate(false)
    }

    pub fn terminate_forcefully(&self) -> io::Result<()> {
        self.terminate(true)
    }

    /// The direct process has exited. Kill any descendants that still hold
    /// inherited pipes or other resources, then disarm PID-based cleanup so a
    /// later drop cannot target a recycled Unix process-group id.
    pub(crate) fn finish_after_owner_exit(&mut self) {
        if !self.active {
            return;
        }
        let _ = self.terminate_forcefully();
        self.active = false;
    }
}

#[cfg(windows)]
impl Drop for ProcessTree {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.job);
        }
    }
}

#[cfg(unix)]
impl Drop for ProcessTree {
    fn drop(&mut self) {
        if self.active {
            let _ = signal_process_group(self.process_group, libc::SIGKILL);
        }
    }
}

#[cfg(unix)]
fn signal_process_group(process_group: i32, signal: i32) -> io::Result<()> {
    let result = unsafe { libc::kill(-process_group, signal) };
    if result == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        Ok(())
    } else {
        Err(error)
    }
}

#[cfg(windows)]
fn windows_process_tree(process_id: u32) -> io::Result<ProcessTree> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
    };

    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() || job == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }

        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) == 0
        {
            let error = io::Error::last_os_error();
            CloseHandle(job);
            return Err(error);
        }

        let process = OpenProcess(
            PROCESS_SET_QUOTA | PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
            0,
            process_id,
        );
        if process.is_null() || process == INVALID_HANDLE_VALUE {
            let error = io::Error::last_os_error();
            CloseHandle(job);
            return Err(error);
        }

        let assigned = AssignProcessToJobObject(job, process);
        let assign_error = if assigned == 0 {
            Some(io::Error::last_os_error())
        } else {
            None
        };
        CloseHandle(process);
        if let Some(error) = assign_error {
            CloseHandle(job);
            return Err(error);
        }

        Ok(ProcessTree { job, active: true })
    }
}

#[cfg(windows)]
fn terminate_windows_job(
    job: windows_sys::Win32::Foundation::HANDLE,
    exit_code: u32,
) -> io::Result<()> {
    let result =
        unsafe { windows_sys::Win32::System::JobObjects::TerminateJobObject(job, exit_code) };
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(windows)]
pub fn configure_background_command(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW};
    command.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
}

#[cfg(not(windows))]
pub fn configure_background_command(_command: &mut Command) {}

/// Spawns a detached child process that survives the parent's exit.
///
/// Intentionally does NOT attach `ManagedChild`, `ProcessTree`, or Windows
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. Stdout and stderr are redirected to
/// `Stdio::null()`, while `stdin` is passed through (e.g. a pipe read-end so
/// an updater helper can wait for parent EOF).
pub fn spawn_detached_with_stdin(command: &mut Command, stdin: Stdio) -> io::Result<u32> {
    command
        .stdin(stdin)
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
        let child = spawn_with_etxtbsy_retry(command)?;
        Ok(child.id())
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
        use windows_sys::Win32::System::Threading::{
            CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS,
        };

        let base_flags = CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS;
        command.creation_flags(base_flags | CREATE_BREAKAWAY_FROM_JOB);
        match spawn_with_etxtbsy_retry(command) {
            Ok(child) => Ok(child.id()),
            Err(error) if error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => {
                command.creation_flags(base_flags);
                let child = spawn_with_etxtbsy_retry(command)?;
                Ok(child.id())
            }
            Err(error) => Err(error),
        }
    }

    #[cfg(not(any(unix, windows)))]
    {
        let child = spawn_with_etxtbsy_retry(command)?;
        Ok(child.id())
    }
}

/// Spawns a detached child process with null stdin, stdout, and stderr.
pub fn spawn_detached(command: &mut Command) -> io::Result<u32> {
    spawn_detached_with_stdin(command, Stdio::null())
}

#[cfg(unix)]
fn spawn_with_etxtbsy_retry(command: &mut Command) -> io::Result<Child> {
    const RETRY_DELAYS_MS: [u64; 6] = [5, 10, 20, 40, 80, 120];
    for delay_ms in RETRY_DELAYS_MS {
        match command.spawn() {
            Ok(child) => return Ok(child),
            Err(error)
                if error.kind() == io::ErrorKind::ExecutableFileBusy
                    || error.raw_os_error() == Some(libc::ETXTBSY) =>
            {
                thread::sleep(Duration::from_millis(delay_ms));
            }
            Err(error) => return Err(error),
        }
    }
    command.spawn()
}

#[cfg(not(unix))]
fn spawn_with_etxtbsy_retry(command: &mut Command) -> io::Result<Child> {
    command.spawn()
}

fn configure_managed_command(command: &mut Command) {
    configure_background_command(command);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
}

pub fn command_for_executable(program: &Path) -> io::Result<Command> {
    resolve_executable(program.as_os_str())
        .map(Command::new)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("executable not found: {}", program.display()),
            )
        })
}

pub fn resolve_executable(program: &OsStr) -> Option<PathBuf> {
    resolve_executable_with(
        program,
        std::env::var_os("PATH").as_deref(),
        std::env::var_os("PATHEXT").as_deref(),
        CURRENT_PLATFORM,
    )
}

pub(crate) fn resolve_executable_with(
    program: &OsStr,
    path: Option<&OsStr>,
    path_ext: Option<&OsStr>,
    platform: PlatformKind,
) -> Option<PathBuf> {
    let candidate = Path::new(program);
    if candidate.components().count() > 1 || candidate.is_absolute() {
        return candidate.is_file().then(|| candidate.to_path_buf());
    }

    let path = path?;
    let extensions = executable_extensions_with(path_ext, platform);
    for directory in std::env::split_paths(path) {
        let direct = directory.join(candidate);
        if direct.is_file() {
            return Some(direct);
        }
        if platform == PlatformKind::Windows && candidate.extension().is_none() {
            for extension in &extensions {
                let mut file_name = candidate.as_os_str().to_os_string();
                file_name.push(extension);
                let file = directory.join(file_name);
                if file.is_file() {
                    return Some(file);
                }
            }
        }
    }
    None
}

fn executable_extensions_with(path_ext: Option<&OsStr>, platform: PlatformKind) -> Vec<OsString> {
    if platform != PlatformKind::Windows {
        return Vec::new();
    }
    path_ext
        .map(|value| {
            value
                .to_string_lossy()
                .split(';')
                .filter(|extension| !extension.is_empty())
                .map(|extension| {
                    if extension.starts_with('.') {
                        OsString::from(extension)
                    } else {
                        OsString::from(format!(".{extension}"))
                    }
                })
                .collect::<Vec<_>>()
        })
        .filter(|extensions| !extensions.is_empty())
        .unwrap_or_else(|| {
            [".COM", ".EXE", ".BAT", ".CMD"]
                .map(OsString::from)
                .to_vec()
        })
}

pub fn run_command_output(command: &mut Command, timeout: Duration) -> io::Result<Output> {
    run_command_output_inner(command, timeout, None)
}

pub fn run_command_output_cancelable(
    command: &mut Command,
    timeout: Duration,
    cancel: &AtomicBool,
) -> io::Result<Output> {
    run_command_output_inner(command, timeout, Some(cancel))
}

/// Runs a managed process while forwarding complete output lines as soon as
/// they are available. Cancellation and timeout terminate the complete process
/// tree, not only the direct child.
pub fn run_command_streaming_cancelable<F>(
    command: &mut Command,
    timeout: Duration,
    cancel: &AtomicBool,
    mut on_line: F,
) -> io::Result<ExitStatus>
where
    F: FnMut(ProcessOutputStream, String),
{
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = ManagedChild::spawn(command)?;
    let stdout = child
        .take_stdout()
        .ok_or_else(|| io::Error::other("child stdout was not piped"))?;
    let stderr = child
        .take_stderr()
        .ok_or_else(|| io::Error::other("child stderr was not piped"))?;
    let (tx, rx) = mpsc::sync_channel(PROCESS_OUTPUT_CHANNEL_CAPACITY);
    let stdout_reader = spawn_line_reader(stdout, ProcessOutputStream::Stdout, tx.clone())?;
    let stderr_reader = match spawn_line_reader(stderr, ProcessOutputStream::Stderr, tx) {
        Ok(reader) => reader,
        Err(error) => {
            let _ = child.terminate(DROP_GRACE_PERIOD);
            wait_for_reader_until(&stdout_reader, Instant::now() + PIPE_READER_GRACE_PERIOD);
            if stdout_reader.is_finished() {
                let _ = join_line_reader(stdout_reader);
            }
            return Err(error);
        }
    };
    let deadline = Instant::now() + timeout;

    let result = loop {
        drain_process_lines(&rx, &mut on_line);
        if cancel.load(Ordering::Acquire) {
            let _ = child.terminate(DROP_GRACE_PERIOD);
            break Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "process was cancelled",
            ));
        }
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.terminate(DROP_GRACE_PERIOD);
                break Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("process exceeded timeout of {} ms", timeout.as_millis()),
                ));
            }
            Ok(None) => thread::sleep(
                PROCESS_POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now())),
            ),
            Err(error) => {
                let _ = child.terminate(DROP_GRACE_PERIOD);
                break Err(error);
            }
        }
    };

    let reader_deadline = Instant::now() + PIPE_READER_GRACE_PERIOD;
    while (!stdout_reader.is_finished() || !stderr_reader.is_finished())
        && Instant::now() < reader_deadline
    {
        drain_process_lines(&rx, &mut on_line);
        thread::sleep(Duration::from_millis(1));
    }
    drain_process_lines(&rx, &mut on_line);
    let stdout_result = if stdout_reader.is_finished() {
        join_line_reader(stdout_reader)
    } else {
        drop(stdout_reader);
        Ok(())
    };
    let stderr_result = if stderr_reader.is_finished() {
        join_line_reader(stderr_reader)
    } else {
        drop(stderr_reader);
        Ok(())
    };
    stdout_result?;
    stderr_result?;
    result
}

/// Result of [`run_command_stdout_with`]: stdout is whatever the caller's reader produced.
pub struct StreamedOutput<T> {
    pub status: ExitStatus,
    pub stdout: T,
    pub stderr: Vec<u8>,
}

/// Runs a managed process like [`run_command_output`], handing stdout to
/// `read_stdout` on the reader thread instead of buffering all of it. Whatever
/// `read_stdout` leaves unread is drained afterwards so the child never blocks
/// on a full pipe.
pub fn run_command_stdout_with<T, F>(
    command: &mut Command,
    timeout: Duration,
    read_stdout: F,
) -> io::Result<StreamedOutput<T>>
where
    T: Send + 'static,
    F: FnOnce(&mut ChildStdout) -> T + Send + 'static,
{
    run_command_with_stdout_reader(command, timeout, None, move |mut stdout: ChildStdout| {
        let value = read_stdout(&mut stdout);
        io::copy(&mut stdout, &mut io::sink())?;
        Ok(value)
    })
}

pub fn run_command_stdout_with_cancelable<T, F>(
    command: &mut Command,
    timeout: Duration,
    cancel: &AtomicBool,
    read_stdout: F,
) -> io::Result<StreamedOutput<T>>
where
    T: Send + 'static,
    F: FnOnce(&mut ChildStdout) -> T + Send + 'static,
{
    run_command_with_stdout_reader(
        command,
        timeout,
        Some(cancel),
        move |mut stdout: ChildStdout| {
            let value = read_stdout(&mut stdout);
            io::copy(&mut stdout, &mut io::sink())?;
            Ok(value)
        },
    )
}

fn run_command_output_inner(
    command: &mut Command,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> io::Result<Output> {
    let output = run_command_with_stdout_reader(command, timeout, cancel, read_pipe)?;
    Ok(Output {
        status: output.status,
        stdout: output.stdout,
        stderr: output.stderr,
    })
}

fn run_command_with_stdout_reader<T, F>(
    command: &mut Command,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    read_stdout: F,
) -> io::Result<StreamedOutput<T>>
where
    T: Send + 'static,
    F: FnOnce(ChildStdout) -> io::Result<T> + Send + 'static,
{
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = ManagedChild::spawn(command)?;
    let stdout = child
        .take_stdout()
        .ok_or_else(|| io::Error::other("child stdout was not piped"))?;
    let stderr = child
        .take_stderr()
        .ok_or_else(|| io::Error::other("child stderr was not piped"))?;
    let stdout_reader = crate::spawn_named("rudis-process-stdout", move || read_stdout(stdout))?;
    let stderr_buffer = Arc::new(Mutex::new(Vec::new()));
    let stderr_buffer_reader = Arc::clone(&stderr_buffer);
    let stderr_reader = match crate::spawn_named("rudis-process-stderr", move || {
        read_pipe_shared(stderr, stderr_buffer_reader)
    }) {
        Ok(reader) => reader,
        Err(error) => {
            let _ = child.terminate(DROP_GRACE_PERIOD);
            wait_for_reader_until(&stdout_reader, Instant::now() + PIPE_READER_GRACE_PERIOD);
            if stdout_reader.is_finished() {
                let _ = join_pipe_reader(stdout_reader);
            }
            return Err(error);
        }
    };

    let deadline = Instant::now() + timeout;
    let status = loop {
        if cancel.is_some_and(|cancel| cancel.load(Ordering::Acquire)) {
            let _ = child.terminate(DROP_GRACE_PERIOD);
            detach_or_join_readers(stdout_reader, stderr_reader);
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "process was cancelled",
            ));
        }
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.terminate(DROP_GRACE_PERIOD);
            detach_or_join_readers(stdout_reader, stderr_reader);
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("process exceeded timeout of {} ms", timeout.as_millis()),
            ));
        }
        thread::sleep(
            PROCESS_POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now())),
        );
    };

    wait_for_readers_until(
        &stdout_reader,
        &stderr_reader,
        Instant::now() + PIPE_READER_GRACE_PERIOD,
    );
    let stdout = if stdout_reader.is_finished() {
        join_pipe_reader(stdout_reader)?
    } else {
        drop(stdout_reader);
        drop(stderr_reader);
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "process stdout reader did not reach EOF after child exit",
        ));
    };
    if stderr_reader.is_finished() {
        join_pipe_reader(stderr_reader)?;
    } else {
        drop(stderr_reader);
    }
    let stderr = take_shared_bytes(&stderr_buffer);
    Ok(StreamedOutput {
        status,
        stdout,
        stderr,
    })
}

fn read_pipe(mut pipe: impl Read) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    pipe.read_to_end(&mut data)?;
    Ok(data)
}

fn read_pipe_shared(mut pipe: impl Read, buffer: Arc<Mutex<Vec<u8>>>) -> io::Result<()> {
    let mut chunk = [0u8; 4096];
    loop {
        let read = pipe.read(&mut chunk)?;
        if read == 0 {
            return Ok(());
        }
        if let Ok(mut guard) = buffer.lock() {
            guard.extend_from_slice(&chunk[..read]);
        }
    }
}

fn take_shared_bytes(buffer: &Mutex<Vec<u8>>) -> Vec<u8> {
    match buffer.lock() {
        Ok(mut guard) => std::mem::take(&mut *guard),
        Err(poisoned) => std::mem::take(&mut *poisoned.into_inner()),
    }
}

fn wait_for_reader_until<T>(reader: &thread::JoinHandle<T>, deadline: Instant) {
    while !reader.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(1));
    }
}

fn wait_for_readers_until<T, U>(
    stdout_reader: &thread::JoinHandle<T>,
    stderr_reader: &thread::JoinHandle<U>,
    deadline: Instant,
) {
    while (!stdout_reader.is_finished() || !stderr_reader.is_finished())
        && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(1));
    }
}

fn detach_or_join_readers<T, U>(
    stdout_reader: thread::JoinHandle<T>,
    stderr_reader: thread::JoinHandle<U>,
) {
    wait_for_readers_until(
        &stdout_reader,
        &stderr_reader,
        Instant::now() + PIPE_READER_GRACE_PERIOD,
    );
    if stdout_reader.is_finished() {
        let _ = stdout_reader.join();
    }
    if stderr_reader.is_finished() {
        let _ = stderr_reader.join();
    }
}

fn join_pipe_reader<T>(handle: thread::JoinHandle<io::Result<T>>) -> io::Result<T> {
    handle
        .join()
        .map_err(|_| io::Error::other("process output reader panicked"))?
}

fn spawn_line_reader<R>(
    mut stream: R,
    output_stream: ProcessOutputStream,
    tx: mpsc::SyncSender<(ProcessOutputStream, String)>,
) -> io::Result<thread::JoinHandle<io::Result<()>>>
where
    R: Read + Send + 'static,
{
    crate::spawn_named("rudis-process-line-reader", move || {
        let mut read_buffer = [0u8; 4096];
        let mut line = Vec::with_capacity(256);
        let mut truncated = false;
        loop {
            let read = stream.read(&mut read_buffer)?;
            if read == 0 {
                break;
            }
            for byte in &read_buffer[..read] {
                if *byte == b'\n' {
                    emit_process_line(&tx, output_stream, &mut line, truncated)?;
                    truncated = false;
                } else if line.len() < PROCESS_OUTPUT_LINE_LIMIT {
                    line.push(*byte);
                } else {
                    truncated = true;
                }
            }
        }
        if !line.is_empty() || truncated {
            emit_process_line(&tx, output_stream, &mut line, truncated)?;
        }
        Ok(())
    })
}

fn emit_process_line(
    tx: &mpsc::SyncSender<(ProcessOutputStream, String)>,
    output_stream: ProcessOutputStream,
    line: &mut Vec<u8>,
    truncated: bool,
) -> io::Result<()> {
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    let mut text = String::from_utf8_lossy(line).into_owned();
    if truncated {
        text.push_str(" … [output line truncated]");
    }
    line.clear();
    tx.send((output_stream, text))
        .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "output receiver closed"))
}

fn drain_process_lines<F>(rx: &mpsc::Receiver<(ProcessOutputStream, String)>, on_line: &mut F)
where
    F: FnMut(ProcessOutputStream, String),
{
    while let Ok((stream, line)) = rx.try_recv() {
        on_line(stream, line);
    }
}

fn join_line_reader(handle: thread::JoinHandle<io::Result<()>>) -> io::Result<()> {
    handle
        .join()
        .map_err(|_| io::Error::other("process line reader panicked"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn sh_command() -> Command {
        command_for_executable(Path::new("sh")).expect("sh must be on PATH")
    }

    #[test]
    fn windows_executable_resolution_uses_pathext_without_shelling_out() {
        let root = std::env::temp_dir().join(format!(
            "rudis-platform-executable-{}",
            crate::next_operation_id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("tool.EXE"), b"").unwrap();
        let search_path = std::env::join_paths([&root]).unwrap();
        let resolved = resolve_executable_with(
            OsStr::new("tool"),
            Some(search_path.as_os_str()),
            Some(OsStr::new(".EXE;.CMD")),
            PlatformKind::Windows,
        );
        assert_eq!(resolved, Some(root.join("tool.EXE")));
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn managed_command_timeout_kills_the_process_group() {
        let mut command = sh_command();
        command.args(["-c", "sleep 30 & wait"]);
        let started = Instant::now();
        let error = run_command_output(&mut command, Duration::from_millis(80)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[cfg(unix)]
    #[test]
    fn managed_child_exit_reaps_background_descendants() {
        let root = std::env::temp_dir().join(format!(
            "rudis-platform-process-tree-{}",
            crate::next_operation_id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let marker = root.join("orphan-marker");

        let mut command = sh_command();
        command
            .arg("-c")
            .arg(r#"(sleep 0.2; printf orphan > "$1") & exit 0"#)
            .arg("rudis-process-test")
            .arg(&marker)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = ManagedChild::spawn(&mut command).unwrap();
        assert!(
            child
                .wait_timeout(Duration::from_secs(5))
                .unwrap()
                .is_some()
        );

        thread::sleep(Duration::from_millis(350));
        assert!(!marker.exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn managed_command_collects_stdout_stderr_and_status() {
        let mut command = sh_command();
        command.args(["-c", "printf out; printf err >&2; exit 7"]);
        let output = run_command_output(&mut command, Duration::from_secs(2)).unwrap();
        assert_eq!(output.status.code(), Some(7));
        assert_eq!(output.stdout, b"out");
        assert_eq!(output.stderr, b"err");
    }

    #[cfg(unix)]
    #[test]
    fn stdout_reader_command_drains_what_the_reader_leaves_unread() {
        let mut command = sh_command();
        command.args([
            "-c",
            "printf head; head -c 1048576 /dev/zero; printf err >&2; exit 3",
        ]);
        let output = run_command_stdout_with(&mut command, Duration::from_secs(5), |stdout| {
            let mut head = [0u8; 4];
            Read::read_exact(stdout, &mut head).map(|()| head)
        })
        .unwrap();
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(&output.stdout.unwrap(), b"head");
        assert_eq!(output.stderr, b"err");
    }

    #[cfg(unix)]
    #[test]
    fn managed_streaming_command_forwards_stdout_and_stderr_lines() {
        let cancel = AtomicBool::new(false);
        let mut command = sh_command();
        command.args([
            "-c",
            "printf 'first\\n'; printf 'problem\\r\\n' >&2; printf 'last'",
        ]);
        let mut lines = Vec::new();
        let status = run_command_streaming_cancelable(
            &mut command,
            Duration::from_secs(2),
            &cancel,
            |stream, line| lines.push((stream, line)),
        )
        .unwrap();
        assert!(status.success());
        assert!(lines.contains(&(ProcessOutputStream::Stdout, "first".to_string())));
        assert!(lines.contains(&(ProcessOutputStream::Stderr, "problem".to_string())));
        assert!(lines.contains(&(ProcessOutputStream::Stdout, "last".to_string())));
    }

    #[cfg(unix)]
    #[test]
    fn managed_streaming_command_bounds_a_single_unterminated_line() {
        let cancel = AtomicBool::new(false);
        let mut command = sh_command();
        command.args([
            "-c",
            "i=0; while [ $i -lt 20000 ]; do printf x; i=$((i + 1)); done",
        ]);
        let mut lines = Vec::new();
        let status = run_command_streaming_cancelable(
            &mut command,
            Duration::from_secs(3),
            &cancel,
            |stream, line| lines.push((stream, line)),
        )
        .unwrap();
        assert!(status.success());
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].0, ProcessOutputStream::Stdout);
        assert!(lines[0].1.ends_with("[output line truncated]"));
        assert!(lines[0].1.len() < 17_000);
    }

    #[cfg(unix)]
    #[test]
    fn cancelled_commands_terminate_the_process_tree() {
        use std::sync::Arc;

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_for_thread = Arc::clone(&cancel);
        let trigger = thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            cancel_for_thread.store(true, Ordering::Release);
        });
        let mut command = sh_command();
        command.args(["-c", "printf 'started\\n'; sleep 30 & wait"]);
        let mut lines = Vec::new();
        let started = Instant::now();
        let error = run_command_streaming_cancelable(
            &mut command,
            Duration::from_secs(5),
            &cancel,
            |stream, line| lines.push((stream, line)),
        )
        .unwrap_err();
        trigger.join().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(lines.contains(&(ProcessOutputStream::Stdout, "started".to_string())));

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_for_thread = Arc::clone(&cancel);
        let trigger = thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            cancel_for_thread.store(true, Ordering::Release);
        });
        let mut command = sh_command();
        command.args(["-c", "sleep 30 & wait"]);
        let started = Instant::now();
        let error = run_command_output_cancelable(&mut command, Duration::from_secs(5), &cancel)
            .unwrap_err();
        trigger.join().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[cfg(any(unix, target_os = "windows"))]
    struct TempDirGuard(PathBuf);

    #[cfg(any(unix, target_os = "windows"))]
    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("{prefix}-{}", crate::next_operation_id()));
            std::fs::create_dir_all(&dir).expect("create temp test dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    #[cfg(any(unix, target_os = "windows"))]
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(target_os = "windows")]
    struct OwnedProcessHandle(windows_sys::Win32::Foundation::HANDLE);

    #[cfg(target_os = "windows")]
    unsafe impl Send for OwnedProcessHandle {}

    #[cfg(target_os = "windows")]
    impl OwnedProcessHandle {
        fn open(pid: u32) -> io::Result<Self> {
            use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
            use windows_sys::Win32::System::Threading::{
                OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
            };

            let handle = unsafe {
                OpenProcess(
                    PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                    0,
                    pid,
                )
            };
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(handle))
        }

        fn wait(&self, timeout_ms: u32) -> u32 {
            use windows_sys::Win32::System::Threading::WaitForSingleObject;

            unsafe { WaitForSingleObject(self.0, timeout_ms) }
        }
    }

    #[cfg(target_os = "windows")]
    impl Drop for OwnedProcessHandle {
        fn drop(&mut self) {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.0);
            }
        }
    }

    #[cfg(target_os = "windows")]
    fn write_grandchild_sleeper_script(dir: &Path) {
        let script = concat!(
            "$dst = $env:RUDIS_TEST_PID_FILE\r\n",
            "$tmp = \"$dst.tmp\"\r\n",
            "[System.IO.File]::WriteAllText($tmp, [string]$PID)\r\n",
            "Move-Item -LiteralPath $tmp -Destination $dst -Force\r\n",
            "Start-Sleep -Seconds 30\r\n",
        );
        std::fs::write(dir.join("grandchild.ps1"), script).expect("write grandchild.ps1");
    }

    #[cfg(target_os = "windows")]
    fn build_grandchild_tree_command(dir: &Path, pid_file: &Path) -> Command {
        let mut command = Command::new("cmd.exe");
        command
            .current_dir(dir)
            .env("RUDIS_TEST_PID_FILE", pid_file)
            .args([
                "/C",
                "powershell.exe",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
                "grandchild.ps1",
            ]);
        command
    }

    #[cfg(target_os = "windows")]
    fn wait_for_pid_file(pid_file: &Path, timeout: Duration) -> Option<u32> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Ok(text) = std::fs::read_to_string(pid_file)
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                return Some(pid);
            }
            thread::sleep(Duration::from_millis(25));
        }
        None
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_managed_child_drop_kills_descendant_process_tree() {
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;

        let root = TempDirGuard::new("rudis-win-job-drop");
        write_grandchild_sleeper_script(root.path());
        let pid_file = root.path().join("grandchild.pid");

        let mut command = build_grandchild_tree_command(root.path(), &pid_file);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = ManagedChild::spawn(&mut command).expect("spawn managed cmd tree");

        let grandchild_pid = wait_for_pid_file(&pid_file, Duration::from_secs(10))
            .expect("grandchild process should write its PID within 10s");
        let grandchild =
            OwnedProcessHandle::open(grandchild_pid).expect("open grandchild process handle");
        assert_ne!(
            grandchild.wait(0),
            WAIT_OBJECT_0,
            "grandchild must still be alive before ManagedChild drop"
        );

        drop(child);

        assert_eq!(
            grandchild.wait(5_000),
            WAIT_OBJECT_0,
            "dropping ManagedChild must kill descendant tree via Windows Job Object"
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_managed_command_timeout_and_cancel_kill_tree() {
        use std::sync::Arc;
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;

        // 1. Short timeout on a sleeping cmd.exe -> ping.exe tree must return TimedOut quickly
        //    (otherwise the grandchild holding inherited stdout/stderr pipes would block join).
        let mut timeout_cmd = Command::new("cmd.exe");
        timeout_cmd.args(["/C", "ping.exe", "-n", "30", "127.0.0.1"]);
        let started = Instant::now();
        let error = run_command_output(&mut timeout_cmd, Duration::from_millis(300)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "timeout must terminate descendant ping.exe promptly instead of waiting 29s"
        );

        // 2. Cancellation via AtomicBool must return Interrupted and terminate the grandchild.
        let root = TempDirGuard::new("rudis-win-job-cancel");
        write_grandchild_sleeper_script(root.path());
        let pid_file = root.path().join("grandchild.pid");

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_for_thread = Arc::clone(&cancel);
        let pid_file_for_thread = pid_file.clone();
        let trigger = thread::spawn(move || {
            let handle = wait_for_pid_file(&pid_file_for_thread, Duration::from_secs(10))
                .map(|pid| OwnedProcessHandle::open(pid).expect("open grandchild handle"));
            cancel_for_thread.store(true, Ordering::Release);
            handle
        });

        let mut cancel_cmd = build_grandchild_tree_command(root.path(), &pid_file);
        let error =
            run_command_output_cancelable(&mut cancel_cmd, Duration::from_secs(20), &cancel)
                .unwrap_err();
        let grandchild = trigger
            .join()
            .expect("cancel helper thread should not panic")
            .expect("grandchild should write its PID within 10s");
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(
            grandchild.wait(5_000),
            WAIT_OBJECT_0,
            "cancelling run_command_output_cancelable must kill descendant tree"
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    #[ignore]
    fn windows_detached_stdin_eof_helper() {
        use std::io::{BufRead, Read};
        use std::path::PathBuf;

        let Some(ready_path) = std::env::var_os("RUDIS_TEST_DETACHED_READY_PATH") else {
            return;
        };
        let Some(out_path) = std::env::var_os("RUDIS_TEST_DETACHED_OUT_PATH") else {
            return;
        };
        let ready_path = PathBuf::from(ready_path);
        let out_path = PathBuf::from(out_path);

        let stdin = io::stdin();
        let mut reader = stdin.lock();
        let mut first_line = String::new();
        reader
            .read_line(&mut first_line)
            .expect("read marker line from detached child stdin");

        let ready_tmp = ready_path.with_extension("txt.tmp");
        std::fs::write(&ready_tmp, b"ready").expect("write ready tmp file");
        std::fs::rename(&ready_tmp, &ready_path).expect("publish ready file");

        let mut rest = String::new();
        reader
            .read_to_string(&mut rest)
            .expect("read detached child stdin until EOF");

        let out_tmp = out_path.with_extension("txt.tmp");
        std::fs::write(&out_tmp, format!("{first_line}{rest}")).expect("write out tmp file");
        std::fs::rename(&out_tmp, &out_path).expect("publish out file");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_spawn_detached_with_stdin_receives_eof() {
        use std::io::Write;

        let root = TempDirGuard::new("rudis-win-detached-eof");
        let ready_file = root.path().join("ready.txt");
        let out_file = root.path().join("out.txt");
        let out_tmp_file = root.path().join("out.txt.tmp");

        let (read_end, mut write_end) = std::io::pipe().expect("create anonymous pipe");
        let mut command = Command::new(std::env::current_exe().expect("current_exe"));
        command
            .args([
                "--exact",
                "process::tests::windows_detached_stdin_eof_helper",
                "--ignored",
            ])
            .env("RUDIS_TEST_DETACHED_READY_PATH", &ready_file)
            .env("RUDIS_TEST_DETACHED_OUT_PATH", &out_file);

        let pid =
            spawn_detached_with_stdin(&mut command, Stdio::from(read_end)).expect("spawn detached");
        assert_ne!(pid, 0);

        write_end
            .write_all(b"rudis-win-eof-marker\n")
            .expect("write marker to detached child stdin");
        write_end.flush().expect("flush pipe write end");

        let ready_deadline = Instant::now() + Duration::from_secs(20);
        while !ready_file.exists() && Instant::now() < ready_deadline {
            thread::sleep(Duration::from_millis(25));
        }
        assert!(
            ready_file.exists(),
            "detached child did not signal readiness after reading stdin marker"
        );

        thread::sleep(Duration::from_millis(100));
        assert!(
            !out_file.exists(),
            "detached child should keep waiting until stdin pipe reaches EOF"
        );

        drop(write_end);

        let out_deadline = Instant::now() + Duration::from_secs(20);
        while !out_file.exists() && Instant::now() < out_deadline {
            thread::sleep(Duration::from_millis(25));
        }
        assert!(
            out_file.exists(),
            "detached child did not finish after stdin EOF (tmp exists: {})",
            out_tmp_file.exists()
        );
        assert_eq!(
            std::fs::read_to_string(&out_file)
                .expect("read marker output after EOF")
                .trim(),
            "rudis-win-eof-marker"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn concurrent_script_creation_and_spawn_retries_etxtbsy() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::{Arc, Barrier};

        const THREADS: usize = 8;
        const ITERATIONS: usize = 16;

        let root = Arc::new(std::env::temp_dir().join(format!(
            "rudis-platform-etxtbsy-{}",
            crate::next_operation_id()
        )));
        std::fs::create_dir_all(root.as_ref()).expect("create temp test dir");
        let barrier = Arc::new(Barrier::new(THREADS));

        let mut handles = Vec::with_capacity(THREADS);
        for thread_idx in 0..THREADS {
            let root = Arc::clone(&root);
            let barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                barrier.wait();
                for iter in 0..ITERATIONS {
                    let script_path = root.join(format!("script-{thread_idx}-{iter}.sh"));
                    std::fs::write(&script_path, b"#!/bin/sh\nprintf ok\n")
                        .expect("write temp script");
                    let perms = std::fs::Permissions::from_mode(0o755);
                    std::fs::set_permissions(&script_path, perms).expect("chmod temp script");

                    let mut command = Command::new(&script_path);
                    let output = run_command_output(&mut command, Duration::from_secs(5))
                        .unwrap_or_else(|error| {
                            panic!(
                                "thread {thread_idx} iter {iter} failed ({:?}): {error}",
                                error.kind()
                            )
                        });
                    assert!(
                        output.status.success(),
                        "temp script exited with {:?}",
                        output.status.code()
                    );
                    assert_eq!(output.stdout, b"ok");
                }
            }));
        }

        for handle in handles {
            handle.join().expect("worker thread panicked");
        }
        let _ = std::fs::remove_dir_all(root.as_ref());
    }

    #[cfg(unix)]
    #[test]
    fn unix_process_tree_disarms_active_unconditionally_after_owner_exit() {
        let mut command = sh_command();
        command
            .args(["-c", "exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = ManagedChild::spawn(&mut command).expect("spawn short-lived child");
        let status = child
            .wait_timeout(Duration::from_secs(5))
            .expect("wait_timeout")
            .expect("child should exit promptly");
        assert!(status.success());
        assert!(
            !child.tree.active,
            "ProcessTree must disarm active after owner exit"
        );

        let mut synthetic = ProcessTree {
            process_group: i32::MAX,
            active: true,
        };
        synthetic.finish_after_owner_exit();
        assert!(
            !synthetic.active,
            "finish_after_owner_exit must clear active unconditionally"
        );

        // Verify that dropping a disarmed ProcessTree does not kill a live process with that PGID.
        let mut sleeper_cmd = sh_command();
        sleeper_cmd
            .args(["-c", "sleep 30"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut sleeper = ManagedChild::spawn(&mut sleeper_cmd).expect("spawn sleeper");
        let sleeper_pgid = i32::try_from(sleeper.child.id()).expect("pid fits i32");
        let disarmed = ProcessTree {
            process_group: sleeper_pgid,
            active: false,
        };
        drop(disarmed);
        assert!(
            sleeper.try_wait().expect("try_wait sleeper").is_none(),
            "dropping a disarmed ProcessTree must not signal a reused PGID"
        );
        sleeper
            .terminate(Duration::from_millis(200))
            .expect("terminate sleeper");
    }

    #[cfg(unix)]
    #[test]
    #[ignore]
    fn unix_detached_stderr_grandchild_helper() {
        use std::io::Write;

        let Some(pid_path) = std::env::var_os("RUDIS_TEST_DETACHED_STDERR_PID_PATH") else {
            return;
        };
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            unsafe {
                let _ = libc::setsid();
                let _ = libc::close(libc::STDOUT_FILENO);
                libc::sleep(30);
                libc::_exit(0);
            }
        }
        std::fs::write(&pid_path, pid.to_string()).expect("write grandchild pid");
        let mut stdout = io::stdout();
        stdout
            .write_all(b"rudis-detached-stderr-ok\n")
            .expect("write stdout marker");
        stdout.flush().expect("flush stdout");
    }

    #[cfg(unix)]
    #[test]
    fn unix_run_command_returns_promptly_when_detached_grandchild_holds_stderr() {
        struct PidKillGuard(Option<i32>);

        impl Drop for PidKillGuard {
            fn drop(&mut self) {
                if let Some(pid) = self.0 {
                    unsafe {
                        let _ = libc::kill(pid, libc::SIGKILL);
                    }
                }
            }
        }

        let dir = TempDirGuard::new("rudis-unix-detached-stderr");

        // 1. run_command_output must return within the reader grace timeout (<5s).
        let pid_file_out = dir.path().join("grandchild-out.pid");
        let mut cmd_out = Command::new(std::env::current_exe().expect("current_exe"));
        cmd_out
            .args([
                "--exact",
                "process::tests::unix_detached_stderr_grandchild_helper",
                "--ignored",
                "--nocapture",
                "--quiet",
            ])
            .env("RUDIS_TEST_DETACHED_STDERR_PID_PATH", &pid_file_out);
        let started = Instant::now();
        let output_res = run_command_output(&mut cmd_out, Duration::from_secs(10));
        let _guard_out = PidKillGuard(
            std::fs::read_to_string(&pid_file_out)
                .ok()
                .and_then(|text| text.trim().parse::<i32>().ok()),
        );
        let output = output_res.expect("run_command_output should not hang on inherited stderr");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "run_command_output took {:?}, expected < 5s",
            started.elapsed()
        );
        assert!(output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("rudis-detached-stderr-ok"),
            "stdout marker missing: {:?}",
            String::from_utf8_lossy(&output.stdout)
        );

        // 2. run_command_streaming_cancelable must also return within <5s.
        let pid_file_stream = dir.path().join("grandchild-stream.pid");
        let mut cmd_stream = Command::new(std::env::current_exe().expect("current_exe"));
        cmd_stream
            .args([
                "--exact",
                "process::tests::unix_detached_stderr_grandchild_helper",
                "--ignored",
                "--nocapture",
                "--quiet",
            ])
            .env("RUDIS_TEST_DETACHED_STDERR_PID_PATH", &pid_file_stream);
        let cancel = AtomicBool::new(false);
        let mut lines = Vec::new();
        let started = Instant::now();
        let status_res = run_command_streaming_cancelable(
            &mut cmd_stream,
            Duration::from_secs(10),
            &cancel,
            |stream, line| lines.push((stream, line)),
        );
        let _guard_stream = PidKillGuard(
            std::fs::read_to_string(&pid_file_stream)
                .ok()
                .and_then(|text| text.trim().parse::<i32>().ok()),
        );
        let status = status_res
            .expect("run_command_streaming_cancelable should not hang on inherited stderr");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "run_command_streaming_cancelable took {:?}, expected < 5s",
            started.elapsed()
        );
        assert!(status.success());
        assert!(
            lines.iter().any(|(stream, line)| {
                *stream == ProcessOutputStream::Stdout && line == "rudis-detached-stderr-ok"
            }),
            "streaming stdout marker missing: {lines:?}"
        );
    }
}
