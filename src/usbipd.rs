//! This module provides objects and functions for interacting with the `usbipd` executable
//! and the USB devices it manages.

use std::ffi::OsString;
use std::fmt::Display;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde::Deserialize;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_CANCELLED, GetLastError, HWND, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, GetCurrentProcessId, GetExitCodeProcess, INFINITE, WaitForSingleObject,
};
use windows_sys::Win32::UI::Shell::{
    FOLDERID_ProgramFiles, FOLDERID_System, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC,
    SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, SHELLEXECUTEINFOW_0, SHGetKnownFolderPath,
    ShellExecuteExW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowThreadProcessId, SW_HIDE,
};
use windows_sys::core::{GUID, PWSTR};

use crate::win_utils::{format_error, is_elevated};

/// usbipd-win's install folder under Program Files, and its executable. Only that copy is ever run: a bare
/// "usbipd" would be searched in the current folder and PATH first, and elevated from there.
const USBIPD_DIR: &str = "usbipd-win";
const USBIPD_FILE: &str = "usbipd.exe";

/// The usbipd executable under `program_files`: `<program_files>\usbipd-win\usbipd.exe`, which must exist, be a
/// file and, links resolved, still lie under `program_files`. Returns the plain (not canonical) path.
pub fn usbipd_under(program_files: &Path) -> Result<PathBuf, String> {
    if !program_files.is_absolute() {
        return Err(format!(
            "The Program Files folder '{}' is not an absolute path.",
            program_files.display()
        ));
    }
    let candidate = program_files.join(USBIPD_DIR).join(USBIPD_FILE);
    let not_found = || {
        format!(
            "usbipd was not found at {}. This tool runs only the usbipd that usbipd-win's installer puts under Program Files; nothing was run.",
            candidate.display()
        )
    };
    let root = std::fs::canonicalize(program_files).map_err(|_| not_found())?;
    let real = std::fs::canonicalize(&candidate).map_err(|_| not_found())?;
    if !real.starts_with(&root) {
        return Err(format!(
            "{} leads outside {} ({}); refusing to run it.",
            candidate.display(),
            program_files.display(),
            real.display()
        ));
    }
    if !real.is_file() {
        return Err(not_found());
    }
    Ok(candidate)
}

/// A known folder's path (SHGetKnownFolderPath), `None` if it cannot be read.
fn known_folder(id: &GUID) -> Option<PathBuf> {
    unsafe {
        let mut raw: PWSTR = std::ptr::null_mut();
        let hr = SHGetKnownFolderPath(id, 0, std::ptr::null_mut(), &mut raw);
        let path = if hr >= 0 && !raw.is_null() {
            let len = (0..).take_while(|&i| *raw.add(i) != 0).count();
            Some(PathBuf::from(OsString::from_wide(
                std::slice::from_raw_parts(raw, len),
            )))
        } else {
            None
        };
        // Freed in every case, as the API asks (a null pointer is accepted)
        CoTaskMemFree(raw as *const _);
        path
    }
}

static USBIPD_PATH: OnceLock<Result<PathBuf, String>> = OnceLock::new();

/// The full path of usbipd-win's usbipd.exe under Program Files, resolved once.
pub fn usbipd_exe() -> Result<&'static Path, String> {
    USBIPD_PATH
        .get_or_init(|| {
            let program_files = known_folder(&FOLDERID_ProgramFiles)
                .ok_or("The Program Files folder cannot be read; nothing was run.")?;
            usbipd_under(&program_files)
        })
        .as_ref()
        .map(|p| p.as_path())
        .map_err(|e| e.clone())
}

/// A `Command` for the resolved usbipd, without a console window.
fn usbipd_command() -> Result<Command, String> {
    let mut cmd = Command::new(usbipd_exe()?);
    cmd.creation_flags(CREATE_NO_WINDOW);
    Ok(cmd)
}

/// An enum representing the state of a USB device in `usbipd`.
pub enum UsbipState {
    None,
    Persisted,
    Shared(bool),
    Attached(bool),
}

impl Display for UsbipState {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> Result<(), std::fmt::Error> {
        match self {
            UsbipState::None => write!(fmt, "Not shared")?,
            UsbipState::Persisted => write!(fmt, "Persisted")?,
            UsbipState::Shared(_) => write!(fmt, "Shared")?,
            UsbipState::Attached(_) => write!(fmt, "Attached")?,
        }

        match self {
            UsbipState::None | UsbipState::Persisted => Ok(()),
            UsbipState::Shared(forced) | UsbipState::Attached(forced) => {
                if *forced {
                    write!(fmt, " (forced)")
                } else {
                    Ok(())
                }
            }
        }
    }
}

/// A struct representing a USB device as returned by `usbipd`.
#[derive(Default, Debug, Clone, Deserialize)]
pub struct UsbDevice {
    #[serde(rename = "BusId")]
    pub bus_id: Option<String>,

    #[serde(rename = "ClientIPAddress")]
    pub client_ip_address: Option<String>,

    #[serde(rename = "Description")]
    pub description: Option<String>,

    #[serde(rename = "InstanceId")]
    pub instance_id: Option<String>,

    #[serde(rename = "IsForced")]
    pub is_forced: bool,

    #[serde(rename = "PersistedGuid")]
    pub persisted_guid: Option<String>,

    #[allow(dead_code)]
    #[serde(rename = "StubInstanceGuid")]
    pub stub_instance_id: Option<String>,
}

impl UsbDevice {
    /// Returns whether the device is connected to the system.
    pub fn is_connected(&self) -> bool {
        self.bus_id.is_some()
    }

    /// Returns whether the device is shared by usbipd.
    pub fn is_bound(&self) -> bool {
        self.is_connected() && self.persisted_guid.is_some()
    }

    /// Returns whether the device is attached to a usbip client.
    pub fn is_attached(&self) -> bool {
        self.is_connected() && self.client_ip_address.is_some()
    }

    /// Returns the VID:PID of the device if available.
    pub fn vid_pid(&self) -> Option<String> {
        // USB\VID_vvvv&PID_pppp\xxxx
        let instance_id = self.instance_id.as_deref()?;
        // VID_vvvv&PID_pppp
        let vid_pid = instance_id.split('\\').nth(1)?;
        // vvvv:pppp
        let vid_pid = vid_pid.replace("VID_", "").replace("&PID_", ":");

        Some(vid_pid)
    }

    /// Returns the serial number of the device if available.
    pub fn serial(&self) -> Option<String> {
        // USB\VID_vvvv&PID_pppp\xxxx
        let instance_id = self.instance_id.as_deref()?;
        // xxxx
        let serial = instance_id.split('\\').nth(2)?;

        // Windows generates instance IDs for devices that do not provide a serial number.
        // Instance IDs are not persistent across disconnections, therefore they do cannot be used
        // to uniquely identify devices. They can be recognized by the presence of ampersands.
        if serial.contains('&') {
            None
        } else {
            Some(serial.to_owned())
        }
    }

    /// Returns the state of the USB device as a `UsbipState` enum.
    pub fn state(&self) -> UsbipState {
        if self.bus_id.is_none() {
            UsbipState::Persisted
        } else if self.is_attached() {
            UsbipState::Attached(self.is_forced)
        } else if self.is_bound() {
            UsbipState::Shared(self.is_forced)
        } else {
            UsbipState::None
        }
    }

    /// Binds the device. Binding needs administrator rights: run directly when the tool is elevated, otherwise as
    /// one elevated usbipd call (a UAC prompt).
    pub fn bind(&self, force: bool) -> Result<(), String> {
        crate::owner::guard_device(self.instance_id.as_deref())?;
        let bus_id = self
            .bus_id
            .as_deref()
            .ok_or("The device does not have a bus ID.")?;

        run(&Op::Bind { bus_id, force })
    }

    /// Unbinds the device. Needs administrator rights, like `bind`.
    pub fn unbind(&self) -> Result<(), String> {
        crate::owner::guard_device(self.instance_id.as_deref())?;
        let guid = self
            .persisted_guid
            .as_deref()
            .ok_or("The device is already unbound.")?;

        run(&Op::Unbind { guid })
    }

    /// Attaches the device. Binds the device if necessary.
    pub fn attach(&self) -> Result<(), String> {
        crate::owner::guard_device(self.instance_id.as_deref())?;
        let bus_id = self
            .bus_id
            .as_deref()
            .ok_or("The device does not have a bus ID.")?;

        if !self.is_bound() {
            self.bind(false)?;
            self.wait(|d| d.is_some_and(|d| d.is_bound()))?;
        }

        run(&Op::Attach { bus_id })
    }

    /// Detaches the device.
    pub fn detach(&self) -> Result<(), String> {
        crate::owner::guard_device(self.instance_id.as_deref())?;
        let bus_id = self
            .bus_id
            .as_deref()
            .ok_or("The device does not have a bus ID.")?;

        run(&Op::Detach { bus_id })
    }

    /// Waits until `wait_cond` is satisfied for the device.
    ///
    /// `wait_cond` receives an optional reference to the updated device.
    /// A value of `None` might mean that either the device was disconnected or
    /// that it was temporarily removed as part of a `usbipd` operation.
    /// Users of this function should take this into account when implementing `wait_cond`.
    /// `wait_cond` should return `true` when the device reaches the desired state
    /// and waiting should stop.
    ///
    /// The maximum wait time is 5 seconds, which takes into account the worst-case
    /// scenario of Windows remounting the USB device after a `usbipd` operation.
    /// If the wait times out, the device is assumed to be lost.
    pub fn wait(&self, wait_cond: fn(Option<&UsbDevice>) -> bool) -> Result<(), String> {
        let start = Instant::now();

        // Wait for the device to be in the desired state with a timeout
        while start.elapsed() < Duration::from_secs(5) {
            let devices = list_devices();
            let device = devices.iter().find(|d| d.instance_id == self.instance_id);
            // Pass Option as we might want to check for the device being removed
            if wait_cond(device) {
                return Ok(());
            }

            std::thread::sleep(std::time::Duration::from_millis(100));
        }

        // Assume the device was disconnected if the maximum wait time was reached
        Err("The device was lost while waiting for the operation to complete.".to_owned())
    }
}

/// Retrieves the list of USB devices from `usbipd`.
pub fn list_devices() -> Vec<UsbDevice> {
    let state_str = {
        // Unreachable after the start-up check (main.rs refuses to start without usbipd)
        let Ok(mut cmd) = usbipd_command() else {
            return Vec::new();
        };
        let cmd = cmd.arg("state").output().unwrap();

        String::from_utf8(cmd.stdout).unwrap()
    };

    #[derive(Deserialize)]
    struct StateResult {
        #[serde(rename = "Devices")]
        devices: Vec<UsbDevice>,
    }

    let state_res: StateResult = serde_json::from_str(&state_str).unwrap();
    state_res.devices
}

/// Spawns a process running the auto-attach loop for the given hardware ID and returns its handle.
///
/// The device **must** be bound before auto-attaching it, otherwise the process will fail and exit.
pub fn auto_attach_device(hw_id: &str) -> Result<std::process::Child, String> {
    crate::owner::guard_hwid(hw_id)?;
    usbipd_command()?
        .args(["attach", "--wsl", "--auto-attach", "--hardware-id", hw_id])
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| err.to_string())
}

/// Spawns a process running the auto-attach loop for the given bus ID and returns its handle.
///
/// The device **must** be bound before auto-attaching it, otherwise the process will fail and exit.
pub fn auto_attach_port(bus_id: &str) -> Result<std::process::Child, String> {
    crate::owner::guard_port()?;
    usbipd_command()?
        .args(["attach", "--wsl", "--auto-attach", "--busid", bus_id])
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| err.to_string())
}

/// Retrieves the list of auto-attach policies from `usbipd`.
pub fn policy_list() -> Vec<String> {
    let policy_str = {
        let Ok(mut cmd) = usbipd_command() else {
            return Vec::new();
        };
        let cmd = cmd.args(["policy", "list"]).output().unwrap();

        String::from_utf8(cmd.stdout).unwrap()
    };

    policy_str
        .lines()
        .map(|line| line.trim().to_owned())
        .collect()
}

/// Adds an AutoBind policy for the given bus ID.
pub fn policy_add(bus_id: &str) -> Result<(), String> {
    run(&Op::PolicyAdd { bus_id })
}

/// Removes the AutoBind policy for the given bus ID.
pub fn policy_remove(bus_id: &str) -> Result<(), String> {
    let lines = policy_list();
    let guid = policy_guid_for_bus(lines.iter().map(String::as_str), bus_id)
        .ok_or("No policy found for the device.".to_string())?;

    run(&Op::PolicyRemove { guid: &guid })
}

/// The guid of the AutoBind policy for exactly `bus_id` in `usbipd policy list` output. A rule line is
/// `<guid>  <effect>  <operation>  <bus id>  <hardware id>` (either id may be blank), so the bus id must be the
/// fourth column of an AutoBind rule, compared whole: 1-1 never matches 11-1 or 1-10, nor a hardware id.
pub fn policy_guid_for_bus<'a>(
    lines: impl IntoIterator<Item = &'a str>,
    bus_id: &str,
) -> Option<String> {
    lines.into_iter().find_map(|line| {
        let cols: Vec<&str> = line.split_whitespace().collect();
        match cols.as_slice() {
            [guid, _effect, "AutoBind", bus, ..] if *bus == bus_id && valid_guid(guid) => {
                Some(guid.to_string())
            }
            _ => None,
        }
    })
}

/// A usbipd operation that changes something. Its command line is fixed words plus one bus id or guid that passed
/// `valid_bus_id` or `valid_guid`, so the parameter string handed to an elevated usbipd carries no other text.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Op<'a> {
    Bind { bus_id: &'a str, force: bool },
    Unbind { guid: &'a str },
    Attach { bus_id: &'a str },
    Detach { bus_id: &'a str },
    PolicyAdd { bus_id: &'a str },
    PolicyRemove { guid: &'a str },
}

impl<'a> Op<'a> {
    /// Whether usbipd refuses the operation without administrator rights. In usbipd-win bind, unbind and the policy
    /// commands check write access; attach --wsl and detach do not.
    pub fn needs_admin(&self) -> bool {
        matches!(
            self,
            Op::Bind { .. } | Op::Unbind { .. } | Op::PolicyAdd { .. } | Op::PolicyRemove { .. }
        )
    }

    /// The arguments, after the device id is validated.
    pub fn args(&self) -> Result<Vec<&'a str>, String> {
        let bus = |b: &'a str| {
            if valid_bus_id(b) {
                Ok(b)
            } else {
                Err(format!("'{}' is not a usbipd bus id (like 1-4).", b))
            }
        };
        let guid = |g: &'a str| {
            if valid_guid(g) {
                Ok(g)
            } else {
                Err(format!("'{}' is not a usbipd guid.", g))
            }
        };
        Ok(match *self {
            Op::Bind { bus_id, force } => {
                let b = bus(bus_id)?;
                if force {
                    vec!["bind", "--force", "--busid", b]
                } else {
                    vec!["bind", "--busid", b]
                }
            }
            Op::Unbind { guid: g } => vec!["unbind", "--guid", guid(g)?],
            Op::Attach { bus_id } => vec!["attach", "--wsl", "--busid", bus(bus_id)?],
            Op::Detach { bus_id } => vec!["detach", "--busid", bus(bus_id)?],
            Op::PolicyAdd { bus_id } => vec![
                "policy",
                "add",
                "--operation",
                "AutoBind",
                "--effect",
                "Allow",
                "--busid",
                bus(bus_id)?,
            ],
            Op::PolicyRemove { guid: g } => vec!["policy", "remove", "--guid", guid(g)?],
        })
    }
}

/// A usbipd bus id: `<bus>-<port>`, each a decimal number from 1 to 65535 without a leading zero.
pub fn valid_bus_id(s: &str) -> bool {
    let part = |p: &str| {
        !p.is_empty()
            && p.len() <= 5
            && !p.starts_with('0')
            && p.bytes().all(|b| b.is_ascii_digit())
            && p.parse::<u16>().is_ok()
    };
    s.split_once('-').is_some_and(|(b, p)| part(b) && part(p))
}

/// A guid as usbipd prints it: 8-4-4-4-12 hex digits, no braces.
pub fn valid_guid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

/// The parameter string for an elevated usbipd. ShellExecuteExW takes one string, so every argument must be a
/// plain token (letters, digits, '-') that needs no quoting; anything else is refused, never quoted.
pub fn params_line(args: &[&str]) -> Result<String, String> {
    for a in args {
        if a.is_empty() || !a.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            return Err(format!("Refusing to pass '{}' to usbipd.", a));
        }
    }
    Ok(args.join(" "))
}

/// How an operation runs.
#[derive(Debug, PartialEq)]
pub enum Route {
    /// usbipd as a child of this process (the tool is elevated, or the operation needs no rights).
    Direct,
    /// One elevated usbipd (UAC), the tray itself staying at its integrity level.
    Elevated,
    /// Directly first; elevated once only if usbipd answers that it needs administrator rights.
    DirectThenElevated,
}

pub fn route(op: &Op, elevated: bool) -> Route {
    if elevated {
        Route::Direct
    } else if op.needs_admin() {
        Route::Elevated
    } else {
        Route::DirectThenElevated
    }
}

/// The message when the UAC prompt is cancelled. Nothing was run.
pub const UAC_CANCELLED: &str = "The administrator prompt was cancelled. Nothing was changed.";

/// Whether an error is the cancelled UAC prompt (shown as a plain message, not as a failure).
pub fn is_cancelled(err: &str) -> bool {
    err == UAC_CANCELLED
}

/// Runs an operation by its route.
fn run(op: &Op) -> Result<(), String> {
    let args = op.args()?;
    match route(op, is_elevated()) {
        Route::Direct => usbipd(&args),
        Route::Elevated => usbipd_elevated(&args),
        Route::DirectThenElevated => usbipd(&args).or_else(|err| {
            if err.contains("administrator") {
                usbipd_elevated(&args)
            } else {
                Err(err)
            }
        }),
    }
}

/// Executes `usbipd` with the given arguments.
fn usbipd(args: &[&str]) -> Result<(), String> {
    match usbipd_command()?.args(args).output() {
        Ok(output) => {
            if output.status.success() {
                Ok(())
            } else {
                let msg = get_error_message(String::from_utf8_lossy(&output.stderr).to_string());
                if msg.is_empty() {
                    Err(format!(
                        "usbipd {} failed ({}).",
                        args.first().unwrap_or(&""),
                        output.status
                    ))
                } else {
                    Err(msg)
                }
            }
        }
        Err(err) => Err(err.to_string()),
    }
}

/// This process's foreground window (the tray menu's or the main window, which the user just clicked), so the UAC
/// prompt comes to the front instead of flashing in the taskbar; null when another process is in front.
fn own_foreground_window() -> HWND {
    unsafe {
        let hwnd = GetForegroundWindow();
        let mut pid = 0u32;
        if !hwnd.is_null()
            && GetWindowThreadProcessId(hwnd, &mut pid) != 0
            && pid == GetCurrentProcessId()
        {
            hwnd
        } else {
            std::ptr::null_mut()
        }
    }
}

/// Executes `usbipd` as administrator: one ShellExecuteExW with the "runas" verb (a UAC prompt), then waits for the
/// process and returns by its exit code. An elevated child's output cannot be read from here, so a failure gives
/// the exit code only.
fn usbipd_elevated(args: &[&str]) -> Result<(), String> {
    let params = params_line(args)?;
    // The full path of usbipd-win's usbipd, started in System32: nothing is looked up in the current folder or PATH
    let exe = usbipd_exe()?;
    let system32 = known_folder(&FOLDERID_System)
        .ok_or("The System32 folder cannot be read; nothing was run.")?;

    let wide = |s: &std::ffi::OsStr| s.encode_wide().chain(Some(0)).collect::<Vec<u16>>();
    let verb = wide("runas".as_ref());
    let file = wide(exe.as_os_str());
    let directory = wide(system32.as_os_str());
    let params_w = wide(params.as_ref());

    let mut shell_exec_info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        // No shell error box: the caller shows the one message
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        hwnd: own_foreground_window(),
        lpVerb: verb.as_ptr(),
        lpFile: file.as_ptr(),
        lpParameters: params_w.as_ptr(),
        lpDirectory: directory.as_ptr(),
        nShow: SW_HIDE,
        hInstApp: std::ptr::null_mut(),
        lpIDList: std::ptr::null_mut(),
        lpClass: std::ptr::null(),
        hkeyClass: std::ptr::null_mut(),
        dwHotKey: 0,
        Anonymous: SHELLEXECUTEINFOW_0 {
            hMonitor: std::ptr::null_mut(),
        },
        hProcess: std::ptr::null_mut(),
    };

    if unsafe { ShellExecuteExW(&mut shell_exec_info as *mut _) } == 0 {
        // Read the error at once, before any other call can overwrite it
        let code = unsafe { GetLastError() };
        return Err(if code == ERROR_CANCELLED {
            UAC_CANCELLED.to_owned()
        } else {
            format!(
                "Could not start usbipd as administrator: {}",
                format_error(code)
            )
        });
    }

    let process = shell_exec_info.hProcess;
    if process.is_null() {
        return Err(
            "usbipd was started as administrator, but its result cannot be read: check the device list.".to_owned(),
        );
    }

    let exit_code = unsafe {
        let mut code = 0u32;
        let waited = WaitForSingleObject(process, INFINITE);
        let read = GetExitCodeProcess(process, &mut code);
        CloseHandle(process);
        (waited == WAIT_OBJECT_0 && read != 0).then_some(code)
    };

    match exit_code {
        Some(0) => Ok(()),
        Some(code) => Err(format!(
            "usbipd {} (as administrator) failed with exit code {}. Its message cannot be read from here: run 'usbipd {}' in an administrator terminal to see it.",
            args.first().unwrap_or(&""),
            code,
            params
        )),
        None => Err(
            "usbipd was started as administrator, but its exit code cannot be read: check the device list.".to_owned(),
        ),
    }
}

/// A `ubpidp` version struct with major, minor, and patch fields.
#[allow(unused)]
pub struct Version {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

/// Static cached version of `usbipd`.
static CACHED_VERSION: OnceLock<Option<Version>> = OnceLock::new();

/// Fetches the version of `usbipd` by spawning a process.
/// This will panic if `usbipd` is not installed, ensure it is before calling this function.
fn fetch_version() -> Option<Version> {
    let cmd = usbipd_command().ok()?.arg("--version").output().ok()?;
    let version_string = String::from_utf8(cmd.stdout).unwrap();

    let version_split: Vec<&str> = version_string.split('+').collect();
    let version_parts: Vec<&str> = version_split.first().unwrap().split('.').collect();

    let parse = |i| -> u32 {
        version_parts
            .get(i)
            .and_then(|part: &&str| part.parse().ok())
            .unwrap_or(0)
    };

    Some(Version {
        major: parse(0),
        minor: parse(1),
        patch: parse(2),
    })
}

/// Returns the cached version of `usbipd`, initializing it on first call.
/// A None option value means `usbipd` is not installed (or was not found in PATH).
pub fn version() -> &'static Option<Version> {
    CACHED_VERSION.get_or_init(fetch_version)
}

/// Extracts the error message from the stderr output of a `usbipd` process.
/// `usbipd` error messages are prefixed with "usbipd: error: ".
pub fn get_error_message(stderr: String) -> String {
    stderr
        .lines()
        .filter(|line| line.starts_with("usbipd: error: "))
        .map(|line| line.strip_prefix("usbipd: error: ").unwrap().to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bus_id_and_guid_validation() {
        for ok in ["1-1", "2-14", "65535-65535", "10-3"] {
            assert!(valid_bus_id(ok), "{ok}");
        }
        for bad in [
            "", "1", "1-", "-1", "0-1", "1-0", "01-2", "1-2-3", "1-2.3", "65536-1", "1 -2", "1-2 ",
            "1-2\"", "1-2&x", "a-b", "１-２",
        ] {
            assert!(!valid_bus_id(bad), "{bad}");
        }
        assert!(valid_guid("0123abcd-89ef-4a5B-8c7d-0123456789AB"));
        for bad in [
            "",
            "{0123abcd-89ef-4a5b-8c7d-0123456789ab}",
            "0123abcd-89ef-4a5b-8c7d-0123456789a",
            "0123abcd-89ef-4a5b-8c7d-0123456789abc",
            "0123abcd 89ef-4a5b-8c7d-0123456789ab",
            "0123abcg-89ef-4a5b-8c7d-0123456789ab",
            "0123abcd-89ef-4a5b-8c7d-01234567\"9ab",
        ] {
            assert!(!valid_guid(bad), "{bad}");
        }
    }

    #[test]
    fn op_args_are_fixed_words_and_a_valid_id() {
        let g = "0123abcd-89ef-4a5b-8c7d-0123456789ab";
        assert_eq!(
            Op::Bind {
                bus_id: "1-4",
                force: true
            }
            .args()
            .unwrap(),
            ["bind", "--force", "--busid", "1-4"]
        );
        assert_eq!(
            Op::Attach { bus_id: "1-4" }.args().unwrap(),
            ["attach", "--wsl", "--busid", "1-4"]
        );
        assert_eq!(
            Op::Detach { bus_id: "1-4" }.args().unwrap(),
            ["detach", "--busid", "1-4"]
        );
        assert_eq!(
            Op::Unbind { guid: g }.args().unwrap(),
            ["unbind", "--guid", g]
        );
        assert_eq!(
            Op::PolicyRemove { guid: g }.args().unwrap(),
            ["policy", "remove", "--guid", g]
        );
        // an id carrying more tokens or shell characters is refused before anything runs
        for bad in ["1-4 --force", "1-4\" & calc", "1-4;x", "1-4\n"] {
            assert!(Op::Detach { bus_id: bad }.args().is_err(), "{bad}");
            assert!(
                Op::Bind {
                    bus_id: bad,
                    force: false
                }
                .args()
                .is_err()
            );
            assert!(Op::PolicyAdd { bus_id: bad }.args().is_err());
        }
        assert!(Op::Unbind { guid: "x y" }.args().is_err());
        assert!(Op::PolicyRemove { guid: "Guid" }.args().is_err());
        // every valid op yields a parameter line of plain tokens
        for op in [
            Op::Bind {
                bus_id: "3-2",
                force: false,
            },
            Op::Unbind { guid: g },
            Op::Attach { bus_id: "3-2" },
            Op::Detach { bus_id: "3-2" },
            Op::PolicyAdd { bus_id: "3-2" },
            Op::PolicyRemove { guid: g },
        ] {
            let line = params_line(&op.args().unwrap()).unwrap();
            assert!(!line.contains('"') && !line.contains("  "), "{line}");
        }
    }

    #[test]
    fn params_line_refuses_what_needs_quoting() {
        assert_eq!(
            params_line(&["bind", "--busid", "1-4"]).unwrap(),
            "bind --busid 1-4"
        );
        for bad in ["", "a b", "a\"b", "a&b", "a^b", "a\tb", "ä", "a/b", "a\\b"] {
            assert!(params_line(&["bind", bad]).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn routes_by_elevation() {
        let bind = Op::Bind {
            bus_id: "1-1",
            force: false,
        };
        let unbind = Op::Unbind {
            guid: "0123abcd-89ef-4a5b-8c7d-0123456789ab",
        };
        let attach = Op::Attach { bus_id: "1-1" };
        let detach = Op::Detach { bus_id: "1-1" };
        // Medium: what needs rights is one elevated call; attach and detach go direct, elevated only if refused
        assert_eq!(route(&bind, false), Route::Elevated);
        assert_eq!(route(&unbind, false), Route::Elevated);
        assert_eq!(
            route(&Op::PolicyAdd { bus_id: "1-1" }, false),
            Route::Elevated
        );
        assert_eq!(route(&attach, false), Route::DirectThenElevated);
        assert_eq!(route(&detach, false), Route::DirectThenElevated);
        // High: the existing direct path for everything
        for op in [bind, unbind, attach, detach] {
            assert_eq!(route(&op, true), Route::Direct);
        }
    }

    #[test]
    fn policy_guid_matches_the_bus_id_column_exactly() {
        let lines = [
            "GUID                                  Effect  Operation  BusId  HardwareId",
            "11111111-1111-1111-1111-111111111111  Allow   AutoBind   11-1",
            "22222222-2222-2222-2222-222222222222  Allow   AutoBind   1-10   1050:0407",
            "33333333-3333-3333-3333-333333333333  Allow   AutoBind          1-1x:0001",
            "44444444-4444-4444-4444-444444444444  Allow   AutoBind   1-1    046d:c52b",
            "55555555-5555-5555-5555-555555555555  Allow   AutoBind   2-1",
        ];
        assert_eq!(
            policy_guid_for_bus(lines, "1-1").as_deref(),
            Some("44444444-4444-4444-4444-444444444444")
        );
        assert_eq!(
            policy_guid_for_bus(lines, "11-1").as_deref(),
            Some("11111111-1111-1111-1111-111111111111")
        );
        assert_eq!(
            policy_guid_for_bus(lines, "1-10").as_deref(),
            Some("22222222-2222-2222-2222-222222222222")
        );
        assert_eq!(policy_guid_for_bus(lines, "3-1"), None);
        assert_eq!(policy_guid_for_bus(lines, "1"), None);
        // only the first lines: 1-1 is not found inside 11-1 or 1-10
        assert_eq!(policy_guid_for_bus(lines[..4].iter().copied(), "1-1"), None);
        // a malformed guid column is not taken
        assert_eq!(
            policy_guid_for_bus(["not-a-guid  Allow  AutoBind  1-1"], "1-1"),
            None
        );
    }

    fn fake_program_files(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("usbipd-pf-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn usbipd_resolves_only_under_program_files() {
        let pf = fake_program_files("ok");
        // missing: refused, nothing guessed
        let e = usbipd_under(&pf).unwrap_err();
        assert!(
            e.contains("not found") && e.contains("nothing was run"),
            "{e}"
        );
        // a folder named usbipd.exe is not the executable
        std::fs::create_dir_all(pf.join(USBIPD_DIR).join(USBIPD_FILE)).unwrap();
        assert!(usbipd_under(&pf).is_err());
        std::fs::remove_dir_all(pf.join(USBIPD_DIR)).unwrap();
        // present: the plain path under the given root
        std::fs::create_dir_all(pf.join(USBIPD_DIR)).unwrap();
        std::fs::write(pf.join(USBIPD_DIR).join(USBIPD_FILE), b"MZ").unwrap();
        let got = usbipd_under(&pf).unwrap();
        assert_eq!(got, pf.join("usbipd-win").join("usbipd.exe"));
        assert!(got.is_absolute());
        // a relative root is refused
        assert!(usbipd_under(Path::new("Program Files")).is_err());
        std::fs::remove_dir_all(&pf).ok();
    }

    #[test]
    fn known_folders_read_from_the_system() {
        // The real SHGetKnownFolderPath calls (no process is started): absolute folders that exist
        for id in [&FOLDERID_ProgramFiles, &FOLDERID_System] {
            let dir = known_folder(id).expect("known folder");
            assert!(dir.is_absolute() && dir.is_dir(), "{}", dir.display());
        }
        let system = known_folder(&FOLDERID_System).unwrap();
        let name = system
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_ascii_lowercase();
        assert_eq!(name, "system32", "{}", system.display());
    }

    #[test]
    fn cancelled_is_recognised() {
        assert!(is_cancelled(UAC_CANCELLED));
        assert!(!is_cancelled("usbipd bind failed"));
    }
}
