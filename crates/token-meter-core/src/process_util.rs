use std::{
    env,
    ffi::OsStr,
    fs,
    io::{self, Read, Seek},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

impl ProcessTree {
    pub(crate) fn spawn(command: &mut Command) -> io::Result<(Self, Child)> {
        let tree = Self::prepare(command)?;
        let mut child = command.spawn()?;
        if let Err(error) = tree.attach(&child) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
        Ok((tree, child))
    }
}

pub(crate) fn prepare_path(command: &mut Command, executable: &Path) {
    #[cfg(target_os = "macos")]
    if let Some(directory) = executable.parent() {
        let existing = env::var_os("PATH").unwrap_or_default();
        if let Ok(path) = env::join_paths(
            std::iter::once(directory.to_path_buf())
                .chain(env::split_paths(&existing).filter(|path| !path.as_os_str().is_empty())),
        ) {
            command.env("PATH", path);
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (command, executable);
}

pub(crate) fn resolve_cli(
    configured: Option<&OsStr>,
    name: &str,
    candidates: Vec<PathBuf>,
) -> Result<PathBuf, String> {
    let valid = |path: &Path| {
        if !path.is_absolute() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::metadata(path).is_ok_and(|metadata| {
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            })
        }
        #[cfg(windows)]
        return regular_non_reparse(path);
        #[cfg(not(any(unix, windows)))]
        path.is_file()
    };
    let missing = || format!("{name} executable was not found.");
    if let Some(path) = configured.map(PathBuf::from) {
        return valid(&path).then_some(path).ok_or_else(missing);
    }
    #[cfg(windows)]
    if let Some(path) = windows_path_executable(name) {
        return Ok(path);
    }
    let path = env::var_os("PATH").unwrap_or_default();
    candidates
        .into_iter()
        .chain(env::split_paths(&path).map(|directory| directory.join(name)))
        .find(|path| valid(path))
        .ok_or_else(missing)
}

pub(crate) fn run_cli(
    executable: &Path,
    args: &[&str],
    config: Option<(&str, &Path)>,
    timeout: Duration,
    cancelled: impl Fn() -> bool,
) -> Result<(ExitStatus, Option<Vec<u8>>), String> {
    // Login opens the system browser. Its output can include credentials and is discarded.
    let capture = !args.contains(&"login");
    let stdout = if capture {
        Some(tempfile::tempfile().map_err(|_| "Could not capture CLI output.")?)
    } else {
        None
    };
    let mut command = Command::new(executable);
    command
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    command.stdout(match &stdout {
        Some(file) => Stdio::from(
            file.try_clone()
                .map_err(|_| "Could not capture CLI output.")?,
        ),
        None => Stdio::null(),
    });
    prepare_path(&mut command, executable);
    if let Some((key, path)) = config {
        command.env(key, path);
        if key == "CODEX_HOME" {
            command
                .env_remove("CODEX_ACCESS_TOKEN")
                .env_remove("OPENAI_API_KEY");
        }
        if key == "CLAUDE_CONFIG_DIR" {
            for name in [
                "CLAUDE_CODE_OAUTH_TOKEN",
                "ANTHROPIC_API_KEY",
                "ANTHROPIC_AUTH_TOKEN",
            ] {
                command.env_remove(name);
            }
        }
    }
    if cancelled() {
        return Err("CLI operation cancelled.".into());
    }
    let (tree, mut child) =
        ProcessTree::spawn(&mut command).map_err(|_| "Could not start the CLI.")?;
    let start = Instant::now();
    let result = loop {
        if cancelled() {
            break Err("CLI operation cancelled.");
        }
        if start.elapsed() >= timeout {
            break Err("CLI operation timed out.");
        }
        if stdout
            .as_ref()
            .and_then(|file| file.metadata().ok())
            .is_some_and(|metadata| metadata.len() > 1_048_576)
        {
            break Err("CLI response is too large.");
        }
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => thread::sleep(Duration::from_millis(25)),
            Err(_) => break Err("Could not wait for the CLI."),
        }
    };
    tree.terminate(&mut child);
    let status = result?;
    let data = if let Some(mut file) = stdout {
        let mut data = Vec::new();
        file.rewind()
            .and_then(|_| file.take(1_048_577).read_to_end(&mut data))
            .map_err(|_| "Could not read CLI output.")?;
        if data.len() > 1_048_576 {
            return Err("CLI response is too large.".into());
        }
        Some(data)
    } else {
        None
    };
    Ok((status, data))
}

#[cfg(windows)]
pub(crate) fn windows_path_executable(name: &str) -> Option<PathBuf> {
    let extensions = env::var_os("PATHEXT")
        .map(|extensions| extensions.to_string_lossy().into_owned())
        .unwrap_or_else(|| ".EXE;.CMD;.BAT".to_owned());

    if let Some(path) = env::var_os("PATH") {
        for directory in env::split_paths(&path).filter(|directory| directory.is_absolute()) {
            for extension in extensions.split(';').filter_map(account_extension) {
                let candidate = directory.join(format!("{name}.{extension}"));
                if regular_non_reparse(&candidate)
                    && let Ok(candidate) = fs::canonicalize(candidate)
                    && regular_non_reparse(&candidate)
                {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

#[cfg(target_os = "windows")]
fn account_extension(extension: &str) -> Option<&'static str> {
    match extension
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase()
        .as_str()
    {
        "exe" => Some("exe"),
        "cmd" => Some("cmd"),
        "bat" => Some("bat"),
        _ => None,
    }
}

#[cfg(target_os = "windows")]
pub(crate) fn regular_non_reparse(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    fs::symlink_metadata(path).is_ok_and(|metadata| {
        metadata.is_file() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
    })
}

#[cfg(unix)]
pub(crate) struct ProcessTree;

#[cfg(unix)]
impl ProcessTree {
    fn prepare(command: &mut Command) -> io::Result<Self> {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
        Ok(Self)
    }

    fn attach(&self, _child: &Child) -> io::Result<()> {
        Ok(())
    }

    pub(crate) fn terminate(&self, child: &mut Child) {
        let group = i32::try_from(child.id())
            .ok()
            .and_then(|pid| pid.checked_neg());
        if group.is_none_or(|group| unsafe { libc::kill(group, libc::SIGKILL) } != 0) {
            let _ = child.kill();
        }
        let _ = child.wait();
    }
}

#[cfg(windows)]
pub(crate) struct ProcessTree(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl ProcessTree {
    fn prepare(command: &mut Command) -> io::Result<Self> {
        use std::ffi::c_void;
        use std::mem::size_of;
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };
        use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED};

        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if job.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &limits as *const _ as *const c_void,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        } == 0
        {
            let error = io::Error::last_os_error();
            unsafe { windows_sys::Win32::Foundation::CloseHandle(job) };
            return Err(error);
        }
        command.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
        Ok(Self(job))
    }

    fn attach(&self, child: &Child) -> io::Result<()> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;

        if unsafe { AssignProcessToJobObject(self.0, child.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        resume_primary_thread(child.id())
    }

    pub(crate) fn terminate(&self, child: &mut Child) {
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;
        unsafe { TerminateJobObject(self.0, 1) };
        let _ = child.wait();
    }
}

#[cfg(windows)]
impl Drop for ProcessTree {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
    }
}

#[cfg(windows)]
fn resume_primary_thread(pid: u32) -> io::Result<()> {
    use std::mem::{size_of, zeroed};
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};

    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let mut entry: THREADENTRY32 = unsafe { zeroed() };
    entry.dwSize = size_of::<THREADENTRY32>() as u32;
    let mut found = false;
    let mut more = unsafe { Thread32First(snapshot, &mut entry) } != 0;
    while more {
        if entry.th32OwnerProcessID == pid {
            let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
            if !thread.is_null() {
                let resumed = unsafe { ResumeThread(thread) };
                unsafe { CloseHandle(thread) };
                if resumed != u32::MAX {
                    found = true;
                    break;
                }
            }
        }
        more = unsafe { Thread32Next(snapshot, &mut entry) } != 0;
    }
    unsafe { CloseHandle(snapshot) };
    found
        .then_some(())
        .ok_or_else(|| io::Error::other("suspended CLI thread could not be resumed"))
}

#[cfg(not(any(unix, windows)))]
pub(crate) struct ProcessTree;

#[cfg(not(any(unix, windows)))]
impl ProcessTree {
    fn prepare(_command: &mut Command) -> io::Result<Self> {
        Ok(Self)
    }

    fn attach(&self, _child: &Child) -> io::Result<()> {
        Ok(())
    }

    pub(crate) fn terminate(&self, child: &mut Child) {
        let _ = child.kill();
        let _ = child.wait();
    }
}
