use std::path::Path;

use super::*;

pub const COLLECT_ONCE: &str = "--token-meter-collect-once";

impl TokenMeterState {
    fn background_marker(&self) -> PathBuf {
        self.data_dir.join("background-enabled")
    }

    pub(super) fn background_available(&self) -> bool {
        cfg!(any(target_os = "macos", target_os = "windows"))
            && !cfg!(debug_assertions)
            && self.source_isolation_root.is_none()
    }

    pub(super) fn background_enabled(&self) -> bool {
        self.background_marker().is_file()
    }

    pub(super) fn set_background(&self, enabled: bool) -> Result<(), String> {
        if !self.background_available() {
            return Err("Background collection is available in installed TokenMeter and DevConsole releases.".into());
        }
        let guard = self.lock_file("background.lock")?;
        guard.lock().map_err(string_error)?;
        let marker = self.background_marker();
        if enabled {
            let executable = std::env::current_exe().map_err(string_error)?;
            set_schedule(self, Some(&executable))?;
            fs::write(&marker, []).map_err(|error| {
                let _ = set_schedule(self, None);
                string_error(error)
            })?;
        } else {
            set_schedule(self, None)?;
            if marker.exists() {
                fs::remove_file(marker).map_err(string_error)?;
            }
        }
        Ok(())
    }
}

pub fn run_once(identifier: &str) -> Result<(), String> {
    if crate::is_token_meter_updater_qa(identifier) || cfg!(debug_assertions) {
        return Ok(());
    }
    let home = dirs::home_dir().ok_or("TokenMeter home directory is unavailable.")?;
    let data = dirs::data_local_dir().ok_or("TokenMeter local data directory is unavailable.")?;
    collect_enabled(&TokenMeterState::new(home, data.join("TokenMeter"), None))
}

pub(super) fn collect_enabled(state: &TokenMeterState) -> Result<(), String> {
    if !state.background_enabled() {
        return Ok(());
    }
    // Start sampling alongside the scan so an initial import cannot delay quota readings.
    let (account_result, scan_result) = std::thread::scope(|scope| {
        let accounts = scope.spawn(|| state.sample_providers(None, true));
        let scan = state.collect_usage_if_due();
        (
            accounts
                .join()
                .unwrap_or_else(|_| Err("Account sampling failed.".into())),
            scan,
        )
    });
    account_result?;
    scan_result
}

#[cfg(target_os = "macos")]
fn set_schedule(state: &TokenMeterState, executable: Option<&Path>) -> Result<(), String> {
    use std::process::Command;

    const LABEL: &str = "local.tokenmeter.background";
    let uid = Command::new("/usr/bin/id")
        .arg("-u")
        .output()
        .map_err(string_error)?;
    let uid = std::str::from_utf8(&uid.stdout)
        .map_err(string_error)?
        .trim();
    if uid.is_empty() || !uid.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("Could not find the current user's launchd session.".into());
    }
    let domain = format!("gui/{uid}");
    let service = format!("{domain}/{LABEL}");
    let agents = state.home_dir.join("Library/LaunchAgents");
    let plist = agents.join(format!("{LABEL}.plist"));
    if Command::new("/bin/launchctl")
        .args(["print", &service])
        .output()
        .map_err(string_error)?
        .status
        .success()
    {
        let result = Command::new("/bin/launchctl")
            .args(["bootout", &service])
            .output()
            .map_err(string_error)?;
        if !result.status.success() {
            return Err("Could not stop the TokenMeter launch agent.".into());
        }
    }
    let Some(executable) = executable else {
        return match fs::remove_file(plist) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(string_error(error)),
        };
    };

    #[derive(Serialize)]
    #[serde(rename_all = "PascalCase")]
    struct Agent<'a> {
        label: &'a str,
        program_arguments: [&'a str; 2],
        start_interval: u32,
        run_at_load: bool,
    }

    fs::create_dir_all(agents).map_err(string_error)?;
    // Create a new file before renaming, so an old symlink is never followed.
    let temporary = plist.with_extension(format!("{}.tmp", Uuid::new_v4()));
    let agent = Agent {
        label: LABEL,
        program_arguments: [
            executable
                .to_str()
                .ok_or("Application path is not Unicode.")?,
            COLLECT_ONCE,
        ],
        start_interval: 60,
        run_at_load: true,
    };
    let written = plist::to_file_xml(&temporary, &agent)
        .map_err(string_error)
        .and_then(|()| fs::rename(&temporary, &plist).map_err(string_error));
    if written.is_err() {
        let _ = fs::remove_file(temporary);
    }
    written?;
    let result = Command::new("/bin/launchctl")
        .args(["bootstrap", &domain])
        .arg(&plist)
        .output()
        .map_err(string_error)?;
    if !result.status.success() {
        let _ = fs::remove_file(plist);
        return Err("Could not register the TokenMeter launch agent.".into());
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn set_schedule(state: &TokenMeterState, executable: Option<&Path>) -> Result<(), String> {
    use std::{os::windows::process::CommandExt, process::Command};
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    let id = state.load_settings()?.local_device_id;
    // Old imported IDs need not be UUIDs. Keep the scheduler name independent of their characters.
    let task = format!(
        "TokenMeter background {}",
        id.bytes().fold(0_u64, |hash, byte| {
            hash.wrapping_mul(31).wrapping_add(u64::from(byte))
        })
    );
    let system = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or("Windows system directory is unavailable.")?;
    let mut command = Command::new(system.join("System32/schtasks.exe"));
    command.creation_flags(CREATE_NO_WINDOW);
    if let Some(executable) = executable {
        let path = executable
            .to_str()
            .ok_or("Application path is not Unicode.")?;
        if path.contains('"') {
            return Err("Application path contains an unsupported character.".into());
        }
        let action = format!("\"{path}\" {COLLECT_ONCE}");
        command.args([
            "/Create", "/SC", "MINUTE", "/MO", "1", "/IT", "/RL", "LIMITED", "/F", "/TN", &task,
            "/TR", &action,
        ]);
    } else {
        command.args(["/Delete", "/TN", &task, "/F"]);
    }
    if !command.output().map_err(string_error)?.status.success() {
        return Err(
            "Windows Task Scheduler could not change the TokenMeter background task.".into(),
        );
    }
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn set_schedule(_: &TokenMeterState, _: Option<&Path>) -> Result<(), String> {
    Err("Background collection is unavailable on this platform.".into())
}
