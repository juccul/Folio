//! Native data paths, durable file publication, and bounded offline subprocesses.
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};
mod instance;
pub use instance::{activate_running_instance, listen_for_activation};

/// Configure the process allocator for low steady-state RAM across worker threads.
pub fn tune_allocator() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        // Limit per-thread glibc malloc arenas and return large/freed blocks promptly.
        libc::mallopt(libc::M_ARENA_MAX, 2);
        libc::mallopt(libc::M_MMAP_THRESHOLD, 128 * 1024);
        libc::mallopt(libc::M_TRIM_THRESHOLD, 128 * 1024);
    }
}

/// On Linux, limit the Vulkan loader to the driver of the GPU the firmware
/// drives the display with (plus lavapipe, the software fallback). Otherwise
/// enumerating adapters loads every installed driver, such as NVIDIA's,
/// which costs tens of megabytes and can wake a discrete GPU Folio never
/// draws on. Any variable that already chooses a driver or GPU wins. Call it
/// before any thread starts.
pub fn select_display_vulkan_driver() {
    #[cfg(target_os = "linux")]
    {
        const CHOSEN: &[&str] = &[
            "VK_LOADER_DRIVERS_SELECT",
            "VK_LOADER_DRIVERS_DISABLE",
            "VK_DRIVER_FILES",
            "VK_ICD_FILENAMES",
            "DRI_PRIME",
            "MESA_VK_DEVICE_SELECT",
            "__NV_PRIME_RENDER_OFFLOAD",
            "ZED_DEVICE_ID",
        ];
        if CHOSEN.iter().any(|name| std::env::var_os(name).is_some()) {
            return;
        }
        if let Some(drivers) = display_vulkan_drivers(std::path::Path::new("/sys/class/drm")) {
            // SAFETY: called at the start of `main`, before other threads.
            unsafe { std::env::set_var("VK_LOADER_DRIVERS_SELECT", drivers) };
        }
    }
}

/// The loader's driver globs for the boot display GPU under `drm`.
#[cfg(target_os = "linux")]
fn display_vulkan_drivers(drm: &std::path::Path) -> Option<&'static str> {
    let mut vendors = std::fs::read_dir(drm).ok()?.flatten().filter_map(|entry| {
        let device = entry.path().join("device");
        let boot = std::fs::read_to_string(device.join("boot_vga")).ok()?;
        (boot.trim() == "1").then(|| std::fs::read_to_string(device.join("vendor")).ok())?
    });
    let vendor = vendors.next()?;
    Some(match vendor.trim() {
        "0x1002" => "*radeon*,*lvp*",
        "0x8086" => "*intel*,*lvp*",
        "0x10de" => "*nvidia*,*nouveau*,*lvp*",
        _ => return None,
    })
}

/// Ask the platform allocator to return unused free heap pages to the OS.
pub fn release_unused_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        libc::malloc_trim(0);
    }
}
pub fn data_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("FOLIO_DATA_DIR") {
        return PathBuf::from(p);
    }
    remembered_library(&default_data_dir().join("startup-library.json"))
        .unwrap_or_else(default_data_dir)
}
pub fn default_data_dir() -> PathBuf {
    #[cfg(windows)]
    {
        return windows_data_dir().join("Folio");
    }
    #[cfg(not(windows))]
    if let Some(p) = std::env::var_os("XDG_DATA_HOME").filter(|p| Path::new(p).is_absolute()) {
        PathBuf::from(p).join("folio")
    } else if let Some(home) = std::env::var_os("HOME").filter(|p| Path::new(p).is_absolute()) {
        PathBuf::from(home).join(".local/share/folio")
    } else {
        std::env::temp_dir().join("folio")
    }
}

/// Compare two directory paths accounting for symlinks and Windows `\\?\`
/// verbatim prefixes produced by `fs::canonicalize`.
pub fn same_directory(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    let norm = |path: &Path| {
        std::fs::canonicalize(path)
            .or_else(|_| std::path::absolute(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    norm(a) == norm(b)
}

fn remembered_library(config: &Path) -> Option<PathBuf> {
    serde_json::from_slice::<PathBuf>(&std::fs::read(config).ok()?)
        .ok()
        .filter(|p| p.is_absolute())
}
fn remember_library(config: &Path, library: &Path) -> std::io::Result<()> {
    let library = std::fs::canonicalize(library)?;
    if !library.join("notes.sqlite3").is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Choose an existing Folio library",
        ));
    }
    let parent = config
        .parent()
        .ok_or_else(|| std::io::Error::other("Invalid preference path"))?;
    std::fs::create_dir_all(parent)?;
    let temporary = config.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(
        &temporary,
        serde_json::to_vec(&library).map_err(std::io::Error::other)?,
    )?;
    publish_file(&temporary, config)
}
pub fn use_library_by_default(library: &Path) -> std::io::Result<()> {
    remember_library(&default_data_dir().join("startup-library.json"), library)
}

#[cfg(windows)]
fn windows_data_dir() -> PathBuf {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::{
        System::Com::CoTaskMemFree,
        UI::Shell::{FOLDERID_LocalAppData, SHGetKnownFolderPath},
    };
    let mut path = std::ptr::null_mut();
    // SAFETY: the API owns the returned nul-terminated buffer until CoTaskMemFree.
    let result =
        unsafe { SHGetKnownFolderPath(&FOLDERID_LocalAppData, 0, std::ptr::null_mut(), &mut path) };
    if !path.is_null() {
        let value = if result >= 0 {
            Some(unsafe {
                let mut length = 0;
                while *path.add(length) != 0 {
                    length += 1;
                }
                std::ffi::OsString::from_wide(std::slice::from_raw_parts(path, length))
            })
        } else {
            None
        };
        // SAFETY: SHGetKnownFolderPath requires freeing non-null buffers even on failure.
        unsafe { CoTaskMemFree(path.cast()) };
        if let Some(value) = value {
            return value.into();
        }
    }
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join("AppData/Local")))
        .expect("Windows did not provide a local application-data directory; use --data-dir")
}

/// Find resources beside the executable or at the root of a bin/ installation.
pub fn bundled_resource(relative: impl AsRef<Path>) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let directory = exe.parent()?;
    [Some(directory), directory.parent()]
        .into_iter()
        .flatten()
        .map(|root| root.join(relative.as_ref()))
        .find(|path| path.is_file())
}

fn executable_name(program: &str) -> std::ffi::OsString {
    #[cfg(windows)]
    if Path::new(program).extension().is_none() {
        return format!("{program}.exe").into();
    }
    program.into()
}

pub fn tool_path(program: &str) -> PathBuf {
    let name = executable_name(program);
    for relative in [
        PathBuf::from("bin").join(&name),
        PathBuf::from("pdf/bin").join(&name),
    ] {
        if let Some(path) = bundled_resource(relative) {
            return path;
        }
    }
    name.into()
}

/// Background tools must not create a console window in the Windows GUI app.
pub fn command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(program);
    configure_command(&mut command);
    command
}

pub fn configure_command(command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    #[cfg(not(windows))]
    let _ = command;
}

pub fn command_available(program: &str) -> bool {
    let resolved = tool_path(program);
    if resolved.is_absolute() {
        return resolved.is_file();
    }
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|p| p.join(&resolved).is_file()))
}

pub trait BackgroundCommand {
    fn spawn_background(&mut self) -> std::io::Result<std::process::Child>;
}
impl BackgroundCommand for Command {
    fn spawn_background(&mut self) -> std::io::Result<std::process::Child> {
        configure_command(self);
        #[cfg(windows)]
        {
            spawn_windows_worker(self, None)
        }
        #[cfg(not(windows))]
        {
            self.spawn()
        }
    }
}

#[cfg(windows)]
fn new_windows_worker_job() -> Result<usize, u32> {
    use windows_sys::Win32::System::JobObjects::*;
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(1) as u32);
        }
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of_val(&limits) as u32,
        ) == 0
        {
            let error = std::io::Error::last_os_error().raw_os_error().unwrap_or(1) as u32;
            windows_sys::Win32::Foundation::CloseHandle(job);
            return Err(error);
        }
        Ok(job as usize)
    }
}

#[cfg(windows)]
fn windows_worker_job() -> std::io::Result<usize> {
    use std::sync::OnceLock;
    // Windows closes this process-owned handle even on an app crash, killing
    // all assigned workers and their descendants. Rust statics live until exit.
    static JOB: OnceLock<Result<usize, u32>> = OnceLock::new();
    let job = JOB.get_or_init(new_windows_worker_job);
    job.as_ref()
        .copied()
        .map_err(|code| std::io::Error::from_raw_os_error(*code as i32))
}

#[cfg(windows)]
fn spawn_windows_worker(
    command: &mut Command,
    call_job: Option<usize>,
) -> std::io::Result<std::process::Child> {
    use std::os::windows::{io::AsRawHandle, process::CommandExt};
    use windows_sys::Win32::System::{
        JobObjects::AssignProcessToJobObject,
        Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED},
    };
    let app_job = windows_worker_job()?;
    // Assign both jobs before the launcher can run, spawn a helper, or exit.
    // Restore the builder flags even if spawning fails so it remains reusable.
    command.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
    let child = command.spawn();
    configure_command(command);
    let mut child = child?;
    let result = (|| {
        for job in std::iter::once(app_job).chain(call_job) {
            // SAFETY: the job and suspended child's process handle are live.
            if unsafe { AssignProcessToJobObject(job as *mut _, child.as_raw_handle()) } == 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        resume_windows_worker(child.id())
    })();
    if let Err(error) = result {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    Ok(child)
}

#[cfg(windows)]
fn resume_windows_worker(pid: u32) -> std::io::Result<()> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{
        Foundation::{ERROR_NO_MORE_FILES, FILETIME, INVALID_HANDLE_VALUE},
        System::{
            Diagnostics::ToolHelp::*,
            Threading::{
                GetThreadTimes, OpenThread, ResumeThread, THREAD_QUERY_LIMITED_INFORMATION,
                THREAD_SUSPEND_RESUME,
            },
        },
    };
    // Stable Rust doesn't expose Child's primary thread handle. A suspended
    // process's earliest-created thread is its primary thread; injected helper
    // threads, if present, must not be mistaken for it.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error());
        }
        let snapshot = OwnedHandle::from_raw_handle(snapshot);
        let mut entry: THREADENTRY32 = std::mem::zeroed();
        entry.dwSize = std::mem::size_of_val(&entry) as u32;
        let mut primary: Option<(u64, OwnedHandle)> = None;
        let mut found = Thread32First(snapshot.as_raw_handle(), &mut entry);
        while found != 0 {
            if entry.th32OwnerProcessID == pid {
                let thread = OpenThread(
                    THREAD_QUERY_LIMITED_INFORMATION | THREAD_SUSPEND_RESUME,
                    0,
                    entry.th32ThreadID,
                );
                if thread.is_null() {
                    let error = std::io::Error::last_os_error();
                    // ERROR_INVALID_PARAMETER (87): transient helper thread exited before OpenThread.
                    if error.raw_os_error() == Some(87) {
                        found = Thread32Next(snapshot.as_raw_handle(), &mut entry);
                        continue;
                    }
                    return Err(error);
                }
                let thread = OwnedHandle::from_raw_handle(thread);
                let mut created: FILETIME = std::mem::zeroed();
                let mut exited: FILETIME = std::mem::zeroed();
                let mut kernel: FILETIME = std::mem::zeroed();
                let mut user: FILETIME = std::mem::zeroed();
                if GetThreadTimes(
                    thread.as_raw_handle(),
                    &mut created,
                    &mut exited,
                    &mut kernel,
                    &mut user,
                ) == 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                let created = (created.dwHighDateTime as u64) << 32 | created.dwLowDateTime as u64;
                if primary
                    .as_ref()
                    .is_none_or(|(earliest, _)| created < *earliest)
                {
                    primary = Some((created, thread));
                }
            }
            found = Thread32Next(snapshot.as_raw_handle(), &mut entry);
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_NO_MORE_FILES as i32) {
            return Err(error);
        }
        let (_, primary) = primary
            .ok_or_else(|| std::io::Error::other("Suspended worker has no primary thread"))?;
        if ResumeThread(primary.as_raw_handle()) == u32::MAX {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Offline calls own their descendants as well as their direct child. Inherited
/// pipes must close before joining the input/output threads, including when a
/// launcher exits successfully while one of its helpers remains alive.
struct WorkerGroup {
    #[cfg(unix)]
    pid: u32,
    #[cfg(windows)]
    job: Option<usize>,
}
impl WorkerGroup {
    fn spawn(command: &mut Command) -> std::io::Result<(std::process::Child, Self)> {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        #[cfg(windows)]
        let group = Self {
            job: Some(
                new_windows_worker_job()
                    .map_err(|code| std::io::Error::from_raw_os_error(code as i32))?,
            ),
        };
        #[cfg(windows)]
        let child = spawn_windows_worker(command, group.job)?;
        #[cfg(not(windows))]
        let child = command.spawn_background()?;
        #[cfg(not(windows))]
        let group = Self {
            #[cfg(unix)]
            pid: child.id(),
        };
        Ok((child, group))
    }
}
impl Drop for WorkerGroup {
    fn drop(&mut self) {
        #[cfg(unix)]
        // SAFETY: process_group(0) gives this call its own child-led group.
        unsafe {
            libc::killpg(self.pid as libc::pid_t, libc::SIGKILL);
        }
        #[cfg(windows)]
        if let Some(job) = self.job.take() {
            // KILL_ON_JOB_CLOSE closes inherited pipes even after the root exits.
            unsafe { windows_sys::Win32::Foundation::CloseHandle(job as *mut _) };
        }
    }
}

/// Thread-safe handle to immediately terminate a [`ManagedChild`] and its
/// descendants (e.g. when a scroll jump preempts an in-flight PDF render).
#[derive(Clone, Default)]
pub struct KillHandle {
    #[cfg(unix)]
    pgid: std::sync::Arc<std::sync::Mutex<Option<libc::pid_t>>>,
    #[cfg(windows)]
    job: std::sync::Arc<std::sync::Mutex<Option<usize>>>,
}
impl KillHandle {
    /// Immediately terminate the child process group / job if still armed.
    pub fn kill(&self) {
        #[cfg(unix)]
        if let Some(pgid) = self
            .pgid
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            // SAFETY: spawned with `process_group(0)` and disarmed before reaping.
            unsafe {
                libc::killpg(pgid, libc::SIGKILL);
            }
        }
        #[cfg(windows)]
        if let Some(job) = self.job.lock().unwrap_or_else(|e| e.into_inner()).take() {
            // KILL_ON_JOB_CLOSE terminates the entire job immediately.
            unsafe { windows_sys::Win32::Foundation::CloseHandle(job as *mut _) };
        }
    }
    fn disarm(&self) {
        #[cfg(unix)]
        {
            self.pgid.lock().unwrap_or_else(|e| e.into_inner()).take();
        }
        #[cfg(windows)]
        if let Some(job) = self.job.lock().unwrap_or_else(|e| e.into_inner()).take() {
            unsafe { windows_sys::Win32::Foundation::CloseHandle(job as *mut _) };
        }
    }
}

/// A background subprocess owned by its caller with streaming stdout and
/// instant cross-thread cancellation via [`KillHandle`].
pub struct ManagedChild {
    child: std::process::Child,
    kill: KillHandle,
    reaped: bool,
}
impl ManagedChild {
    pub fn kill_handle(&self) -> KillHandle {
        self.kill.clone()
    }
    pub fn take_stdout(&mut self) -> Option<std::process::ChildStdout> {
        self.child.stdout.take()
    }
    pub fn kill_and_wait(&mut self) {
        if self.reaped {
            return;
        }
        self.kill.kill();
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.reaped = true;
    }
    pub fn wait(mut self) -> std::io::Result<std::process::ExitStatus> {
        #[cfg(unix)]
        // Disarm before reaping so a late `kill()` cannot signal a recycled PID.
        self.kill.disarm();
        let status = self.child.wait();
        #[cfg(windows)]
        self.kill.disarm();
        self.reaped = true;
        status
    }
}
impl Drop for ManagedChild {
    fn drop(&mut self) {
        self.kill_and_wait();
    }
}

/// Spawn a subprocess with null stdin/stderr and piped stdout inside an isolated
/// process group (Unix) or Job Object (Windows) for instant cancellation.
pub fn spawn_managed(command: &mut Command) -> std::io::Result<ManagedChild> {
    configure_command(command);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
        let child = command.spawn_background()?;
        let pgid = child.id() as libc::pid_t;
        Ok(ManagedChild {
            child,
            kill: KillHandle {
                pgid: std::sync::Arc::new(std::sync::Mutex::new(Some(pgid))),
            },
            reaped: false,
        })
    }
    #[cfg(windows)]
    {
        let job = new_windows_worker_job()
            .map_err(|code| std::io::Error::from_raw_os_error(code as i32))?;
        let child = match spawn_windows_worker(command, Some(job)) {
            Ok(child) => child,
            Err(error) => {
                unsafe { windows_sys::Win32::Foundation::CloseHandle(job as *mut _) };
                return Err(error);
            }
        };
        Ok(ManagedChild {
            child,
            kill: KillHandle {
                job: std::sync::Arc::new(std::sync::Mutex::new(Some(job))),
            },
            reaped: false,
        })
    }
}

pub struct Output {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}
pub fn run(
    command: &mut Command,
    input: Option<&[u8]>,
    timeout: Duration,
) -> std::io::Result<Output> {
    configure_command(command);
    command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (mut child, group) = WorkerGroup::spawn(command)?;
    let out = child.stdout.take().unwrap();
    let err = child.stderr.take().unwrap();
    let read = |mut reader: Box<dyn Read + Send>| {
        thread::spawn(move || {
            let mut data = Vec::new();
            reader.by_ref().take(8_000_000).read_to_end(&mut data)?;
            // Retain bounded diagnostics while continuing to drain the pipe.
            // Closing it early can abort or stall an otherwise successful tool.
            std::io::copy(&mut reader, &mut std::io::sink())?;
            Ok::<_, std::io::Error>(data)
        })
    };
    let stdout = read(Box::new(out));
    let stderr = read(Box::new(err));
    let start = Instant::now();
    let status = thread::scope(|scope| {
        // A worker that stops reading must not hold the caller indefinitely in
        // write_all before the deadline even starts. Borrow input without a copy.
        let writer = input.map(|input| {
            let mut stdin = child.stdin.take().unwrap();
            scope.spawn(move || stdin.write_all(input))
        });
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Err(error) => break Err(error),
                Ok(None) if start.elapsed() >= timeout => {
                    break Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "Offline worker exceeded its time limit",
                    ));
                }
                Ok(None) => thread::sleep(Duration::from_millis(10)),
            }
        };
        if status.is_err() {
            // Terminate the whole process group / job before reaping the leader so
            // its PID cannot be reused before killpg runs.
            let _ = child.kill();
            drop(group);
            let _ = child.wait();
        } else {
            drop(group);
        }
        let written = writer
            .map(|writer| {
                writer
                    .join()
                    .map_err(|_| std::io::Error::other("stdin worker failed"))?
            })
            .unwrap_or(Ok(()));
        // Prefer the deadline/process error over the resulting broken pipe.
        let status = status?;
        written?;
        Ok::<_, std::io::Error>(status)
    });
    let stdout = stdout
        .join()
        .map_err(|_| std::io::Error::other("stdout worker failed"))??;
    let stderr = stderr
        .join()
        .map_err(|_| std::io::Error::other("stderr worker failed"))??;
    let status = status?;
    if !status.success() {
        return Err(std::io::Error::other(format!(
            "Offline tool exited with {status}: {}",
            String::from_utf8_lossy(&stderr)
        )));
    }
    Ok(Output { stdout, stderr })
}
pub fn copy_asset(
    source: &Path,
    root: &Path,
    id: &str,
    extension: &str,
) -> std::io::Result<PathBuf> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    std::fs::create_dir_all(root)?;
    let target = root.join(format!("{id}.{extension}"));
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let temporary = root.join(format!(
        ".asset-{}-{}-{seq}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let mut created = false;
    let result = (|| {
        // Asset copies are owned by Folio. Do not inherit a source PDF/image's
        // read-only attribute; Windows requires write access when flushing it.
        let mut input = std::fs::File::open(source)?;
        let mut output = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        created = true;
        std::io::copy(&mut input, &mut output)?;
        drop(output);
        publish_file(&temporary, &target)?;
        Ok::<_, std::io::Error>(())
    })();
    if result.is_err() && created {
        let _ = std::fs::remove_file(&temporary);
    }
    result?;
    Ok(target)
}

#[derive(Debug)]
pub struct DataDirLock(std::fs::File);
impl Drop for DataDirLock {
    fn drop(&mut self) {
        // Explicit unlock also releases transient fork-inherited descriptors in
        // other workers before exec closes them. Closing our descriptor alone
        // can otherwise delay a same-process reopen under concurrent spawning.
        let _ = self.0.unlock();
    }
}

/// Keep one writer process per data directory for the lifetime of the guard.
pub fn lock_data_dir(root: &Path) -> std::io::Result<DataDirLock> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(root.join("session.lock"))?;
    file.try_lock().map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "Folio is already running for this data directory",
        ),
        std::fs::TryLockError::Error(error) => error,
    })?;
    Ok(DataDirLock(file))
}

/// Flush a completed temporary file and publish it on the same filesystem.
/// Callers must close writers before calling this function. On Unix we also
/// fsync the parent directory; Windows uses a write-through MoveFileEx instead.
pub fn publish_file(temporary: &Path, target: &Path) -> std::io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .open(temporary)?
        .sync_all()?;
    #[cfg(not(windows))]
    std::fs::rename(temporary, target)?;
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
        };
        let wide = |path: &Path| -> std::io::Result<Vec<u16>> {
            let mut value: Vec<_> = path.as_os_str().encode_wide().collect();
            if value.contains(&0) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "Path contains a nul character",
                ));
            }
            value.push(0);
            Ok(value)
        };
        let source = wide(temporary)?;
        let destination = wide(target)?;
        // SAFETY: both paths remain valid nul-terminated UTF-16 buffers.
        if unsafe {
            MoveFileExW(
                source.as_ptr(),
                destination.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error());
        }
    }
    sync_directory(
        target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new(".")),
    )
}

pub fn sync_directory(path: &Path) -> std::io::Result<()> {
    #[cfg(not(windows))]
    std::fs::File::open(path)?.sync_all()?;
    #[cfg(windows)]
    let _ = path; // Windows has no equivalent to opening a directory for fsync.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "subprocess fixture launched by the deadline/output regression"]
    #[allow(clippy::zombie_processes)] // Deliberate orphan; the caller owns and kills its process group/job.
    fn subprocess_fixture() {
        match std::env::var("FOLIO_SUBPROCESS_FIXTURE").as_deref() {
            Ok("blocked") => thread::sleep(Duration::from_secs(5)),
            #[cfg(windows)]
            Ok("background-owner") => {
                let child = command(std::env::current_exe().unwrap())
                    .args([
                        "--ignored",
                        "--exact",
                        "tests::subprocess_fixture",
                        "--nocapture",
                    ])
                    .env("FOLIO_SUBPROCESS_FIXTURE", "blocked")
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn_background()
                    .unwrap();
                println!("WORKER_PID={}", child.id());
                std::io::stdout().flush().unwrap();
                thread::sleep(Duration::from_secs(5));
            }
            Ok(mode @ ("descendant-output" | "descendant-blocked" | "descendant-fast")) => {
                let mut child = command(std::env::current_exe().unwrap());
                child
                    .args([
                        "--ignored",
                        "--exact",
                        "tests::subprocess_fixture",
                        "--nocapture",
                    ])
                    .env("FOLIO_SUBPROCESS_FIXTURE", "blocked")
                    .stderr(Stdio::null());
                // Inherit the pipe while the launcher either exits or blocks.
                let _child = child.spawn().unwrap();
                if mode == "descendant-output" {
                    std::io::stdout()
                        .lock()
                        .write_all(&vec![b'x'; 9_000_000])
                        .unwrap();
                } else if mode == "descendant-blocked" {
                    thread::sleep(Duration::from_secs(5));
                }
            }
            Ok("output") => std::io::stdout()
                .lock()
                .write_all(&vec![b'x'; 9_000_000])
                .unwrap(),
            _ => panic!("subprocess fixture needs a mode"),
        }
    }
    #[test]
    fn offline_deadline_includes_blocked_input_and_output_remains_bounded() {
        let fixture = |mode| {
            let mut command = command(std::env::current_exe().unwrap());
            command
                .args([
                    "--ignored",
                    "--exact",
                    "tests::subprocess_fixture",
                    "--nocapture",
                ])
                .env("FOLIO_SUBPROCESS_FIXTURE", mode);
            command
        };
        let start = Instant::now();
        let error = run(
            &mut fixture("blocked"),
            Some(&vec![0; 1_000_000]),
            Duration::from_millis(100),
        )
        .err()
        .expect("blocked input must time out");
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(3));
        let output = run(&mut fixture("output"), None, Duration::from_secs(10)).unwrap();
        assert_eq!(output.stdout.len(), 8_000_000);
        assert!(output.stdout.ends_with(b"xxxx"));
        let start = Instant::now();
        let output = run(
            &mut fixture("descendant-output"),
            None,
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(output.stdout.len(), 8_000_000);
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "A successful launcher left its output pipe open"
        );
        let start = Instant::now();
        let error = run(
            &mut fixture("descendant-blocked"),
            Some(&vec![0; 1_000_000]),
            Duration::from_millis(100),
        )
        .err()
        .unwrap();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "A descendant held stdin/stdout open past the deadline"
        );
        // A fast launcher must belong to its cleanup group/job before it can
        // fork a pipe-inheriting helper or exit. Reuse the same command builder.
        let mut fast = fixture("descendant-fast");
        for _ in 0..16 {
            let start = Instant::now();
            run(&mut fast, None, Duration::from_secs(2)).unwrap();
            assert!(
                start.elapsed() < Duration::from_secs(3),
                "A fast launcher escaped descendant cleanup"
            );
        }
        // A failed spawn must also leave the command builder usable.
        fast.current_dir(directory("worker-cwd"));
        let cwd = fast.get_current_dir().unwrap().to_path_buf();
        std::fs::remove_dir(&cwd).unwrap();
        assert!(run(&mut fast, None, Duration::from_secs(2)).is_err());
        std::fs::create_dir(&cwd).unwrap();
        run(&mut fast, None, Duration::from_secs(2)).unwrap();
        std::fs::remove_dir(cwd).unwrap();
        #[cfg(windows)]
        {
            use std::{
                io::BufRead,
                os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
            };
            use windows_sys::Win32::{
                Foundation::WAIT_OBJECT_0,
                System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
            };
            // Launch a separate app owner without our jobs, then crash it.
            // Its long-lived background worker must die when its job closes.
            let mut owner = fixture("background-owner")
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let output = std::io::BufReader::new(owner.stdout.take().unwrap());
            let pid: u32 = output
                .lines()
                .map(Result::unwrap)
                .find_map(|line| line.strip_prefix("WORKER_PID=").map(str::to_owned))
                .expect("Worker owner did not start its child")
                .parse()
                .unwrap();
            let worker = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
            assert!(!worker.is_null(), "Worker exited before its owner");
            let worker = unsafe { OwnedHandle::from_raw_handle(worker) };
            owner.kill().unwrap();
            owner.wait().unwrap();
            assert_eq!(
                unsafe { WaitForSingleObject(worker.as_raw_handle(), 2000) },
                WAIT_OBJECT_0,
                "Crashing the app left its background worker alive"
            );
        }
    }
    fn directory(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "folio-platform-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }
    #[test]
    fn remembered_library_survives_restart_and_failed_replacement() {
        let root = directory("startup");
        let library = root.join("recovered");
        std::fs::create_dir(&library).unwrap();
        std::fs::write(library.join("notes.sqlite3"), b"test").unwrap();
        let config = root.join("startup-library.json");
        remember_library(&config, &library).unwrap();
        assert_eq!(
            remembered_library(&config),
            Some(std::fs::canonicalize(&library).unwrap())
        );
        assert!(remember_library(&config, &root.join("missing")).is_err());
        assert_eq!(
            remembered_library(&config),
            Some(std::fs::canonicalize(&library).unwrap())
        );
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    #[cfg(target_os = "linux")]
    fn vulkan_drivers_follow_the_boot_display_gpu() {
        let root = directory("drm");
        let card = |name: &str, vendor: &str, boot: &str| {
            let device = root.join(name).join("device");
            std::fs::create_dir_all(&device).unwrap();
            std::fs::write(device.join("vendor"), vendor).unwrap();
            std::fs::write(device.join("boot_vga"), boot).unwrap();
        };
        assert_eq!(display_vulkan_drivers(&root), None);
        card("card0", "0x10de\n", "0\n");
        card("card1", "0x1002\n", "1\n");
        std::fs::create_dir_all(root.join("card1-eDP-1")).unwrap();
        assert_eq!(display_vulkan_drivers(&root), Some("*radeon*,*lvp*"));
        std::fs::remove_dir_all(&root).unwrap();
    }
    #[test]
    fn importing_read_only_assets_preserves_source_and_publishes_owned_copy() {
        let root = directory("read-only");
        let source = root.join("source.pdf");
        std::fs::write(&source, b"read-only source").unwrap();
        let mut permissions = std::fs::metadata(&source).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&source, permissions.clone()).unwrap();
        let target = copy_asset(&source, &root, "owned", "pdf").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"read-only source");
        assert!(!std::fs::metadata(target).unwrap().permissions().readonly());
        assert!(std::fs::metadata(&source).unwrap().permissions().readonly());
        #[cfg(windows)]
        {
            permissions.set_readonly(false);
            std::fs::set_permissions(source, permissions).unwrap();
        }
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn lock_rejects_second_writer_and_hands_launches_to_the_owner() {
        let root = directory("lock");
        let first = lock_data_dir(&root).unwrap();
        assert_eq!(
            lock_data_dir(&root).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert!(!activate_running_instance(&root, Some("token")));
        let (sender, tokens) = std::sync::mpsc::channel();
        listen_for_activation(&root, move |token| sender.send(token).is_ok()).unwrap();
        assert!(activate_running_instance(&root, Some("launcher\ntoken")));
        assert!(activate_running_instance(&root, None));
        assert_eq!(tokens.recv().unwrap().as_deref(), Some("launchertoken"));
        assert_eq!(tokens.recv().unwrap(), None);
        // A new lock owner replaces a socket left behind by its predecessor; an
        // owner that cannot activate (e.g. while quitting) does not confirm.
        #[cfg(unix)]
        {
            listen_for_activation(&root, |_| false).unwrap();
            assert!(!activate_running_instance(&root, None));
            assert!(tokens.try_recv().is_err());
        }
        drop(first);
        drop(lock_data_dir(&root).unwrap());
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn owner_drop_releases_lock_even_with_an_inherited_handle() {
        let root = directory("inherited-lock");
        let owner = lock_data_dir(&root).unwrap();
        let inherited = owner.0.try_clone().unwrap();
        drop(owner);
        drop(lock_data_dir(&root).unwrap());
        drop(inherited);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn publication_replaces_existing_file_and_preserves_it_on_failure() {
        let root = directory("publish");
        let target = root.join("résultat with spaces.txt");
        let temporary = root.join("staged.tmp");
        std::fs::write(&target, b"old").unwrap();
        std::fs::write(&temporary, b"new").unwrap();
        publish_file(&temporary, &target).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert!(!temporary.exists());
        assert!(publish_file(&temporary, &target).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        std::fs::remove_dir_all(root).unwrap();
    }
}
