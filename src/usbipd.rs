//! This module provides objects and functions for interacting with the `usbipd` executable
//! and the USB devices it manages.

use std::fmt::Display;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde::Deserialize;
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, GetLastError, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, GetExitCodeProcess, INFINITE, WaitForSingleObject,
};
use windows_sys::Win32::UI::Shell::{
    SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, SHELLEXECUTEINFOW_0,
    ShellExecuteExW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

use crate::win_utils::{format_error, is_elevated};

/// The `usbipd` executable name.
const USBIPD_EXE: &str = "usbipd";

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
        let cmd = Command::new(USBIPD_EXE)
            .arg("state")
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .unwrap();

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
    Command::new(USBIPD_EXE)
        .args(["attach", "--wsl", "--auto-attach", "--hardware-id", hw_id])
        .creation_flags(CREATE_NO_WINDOW)
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| err.to_string())
}

/// Spawns a process running the auto-attach loop for the given bus ID and returns its handle.
///
/// The device **must** be bound before auto-attaching it, otherwise the process will fail and exit.
pub fn auto_attach_port(bus_id: &str) -> Result<std::process::Child, String> {
    crate::owner::guard_port()?;
    Command::new(USBIPD_EXE)
        .args(["attach", "--wsl", "--auto-attach", "--busid", bus_id])
        .creation_flags(CREATE_NO_WINDOW)
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| err.to_string())
}

/// Retrieves the list of auto-attach policies from `usbipd`.
pub fn policy_list() -> Vec<String> {
    let policy_str = {
        let cmd = Command::new(USBIPD_EXE)
            .args(["policy", "list"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .unwrap();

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
    let guid = policy_list()
        .iter()
        .find(|line| line.contains(bus_id))
        .and_then(|line| {
            line.split_whitespace()
                .next()
                .unwrap_or_default()
                .to_owned()
                .into()
        })
        .ok_or("No policy found for the device.".to_string())?;

    run(&Op::PolicyRemove { guid: &guid })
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
    match Command::new(USBIPD_EXE)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    {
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

/// Executes `usbipd` as administrator: one ShellExecuteExW with the "runas" verb (a UAC prompt), then waits for the
/// process and returns by its exit code. An elevated child's output cannot be read from here, so a failure gives
/// the exit code only.
fn usbipd_elevated(args: &[&str]) -> Result<(), String> {
    let params = params_line(args)?;

    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let verb = wide("runas");
    let file = wide(USBIPD_EXE);
    let params_w = wide(&params);

    let mut shell_exec_info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        hwnd: std::ptr::null_mut(),
        lpVerb: verb.as_ptr(),
        lpFile: file.as_ptr(),
        lpParameters: params_w.as_ptr(),
        lpDirectory: std::ptr::null(),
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
    let cmd = Command::new(USBIPD_EXE)
        .arg("--version")
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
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
    fn cancelled_is_recognised() {
        assert!(is_cancelled(UAC_CANCELLED));
        assert!(!is_cancelled("usbipd bind failed"));
    }
}
