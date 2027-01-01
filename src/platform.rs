//! Windows integration: verified process termination and the per-user
//! `Run` registry entry used for "Start with Windows".

use std::fmt;
use std::sync::OnceLock;

use windows::Win32::Foundation::{
    CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, FILETIME, HANDLE, WAIT_FAILED, WAIT_OBJECT_0,
    WAIT_TIMEOUT, WIN32_ERROR,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_EXPAND_SZ,
    REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegDeleteValueW,
    RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::Win32::System::SystemInformation::GetWindowsDirectoryW;
use windows::Win32::System::Threading::{
    GetCurrentProcessId, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
};
use windows::core::PCWSTR;

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const AUTOSTART_VALUE_NAME: &str = "VramMonitor";
const TERMINATE_WAIT_MS: u32 = 1500;

/// Seconds between the Windows FILETIME epoch (1601) and the Unix epoch (1970).
const WINDOWS_TO_UNIX_EPOCH_SECONDS: u64 = 11_644_473_600;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KillError {
    /// Our own process or a system PID was targeted.
    Refused,
    /// `OpenProcess` failed with this Win32 error code.
    Open(u32),
    /// The process had already exited before it could be terminated.
    AlreadyExited,
    /// The snapshot's process start time did not match the process now using that PID.
    StartTimeMismatch,
    /// `GetProcessTimes` failed with this Win32 error code.
    QueryTimes(u32),
    /// `TerminateProcess` failed with this Win32 error code.
    Terminate(u32),
    /// The process did not signal exit within the wait period.
    TimedOut,
    /// `WaitForSingleObject` failed.
    WaitFailed,
}

impl fmt::Display for KillError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused => write!(f, "refused to terminate a protected process"),
            Self::Open(code) => write!(f, "could not open process (Windows error {code})"),
            Self::AlreadyExited => write!(f, "process already exited"),
            Self::StartTimeMismatch => write!(f, "PID now belongs to a different process"),
            Self::QueryTimes(code) => {
                write!(
                    f,
                    "could not verify process identity (Windows error {code})"
                )
            }
            Self::Terminate(code) => write!(f, "termination failed (Windows error {code})"),
            Self::TimedOut => write!(f, "timed out waiting for the process to exit"),
            Self::WaitFailed => write!(f, "could not wait for the process to exit"),
        }
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn win32_code(error: &windows::core::Error) -> u32 {
    (error.code().0 as u32) & 0xFFFF
}

fn filetime_to_unix_seconds(time: FILETIME) -> u64 {
    let ticks = ((time.dwHighDateTime as u64) << 32) | time.dwLowDateTime as u64;
    (ticks / 10_000_000).saturating_sub(WINDOWS_TO_UNIX_EPOCH_SECONDS)
}

/// Returns the Windows directory (for example `C:\Windows`) from
/// `GetWindowsDirectoryW`, queried once per process lifetime.
pub fn windows_directory() -> &'static str {
    static WINDOWS_DIRECTORY: OnceLock<String> = OnceLock::new();
    WINDOWS_DIRECTORY
        .get_or_init(|| {
            let needed = unsafe { GetWindowsDirectoryW(None) } as usize;
            if needed == 0 {
                return String::new();
            }
            let mut buffer = vec![0u16; needed + 1];
            let written = unsafe { GetWindowsDirectoryW(Some(&mut buffer)) } as usize;
            if written == 0 || written >= buffer.len() {
                return String::new();
            }
            String::from_utf16_lossy(&buffer[..written])
        })
        .as_str()
}

/// Forcibly terminates `pid`, but only if it is still the same process that
/// was observed when the snapshot was taken.
///
/// The snapshot's `expected_start_time` is seconds since the Unix epoch, as
/// reported by `sysinfo::Process::start_time`. Before termination, the live
/// process creation time is queried with `GetProcessTimes` and compared. This
/// prevents killing an unrelated process that happens to reuse the PID.
pub fn terminate_verified(pid: u32, expected_start_time: u64) -> Result<(), KillError> {
    if pid == 0 || pid == 4 || pid == unsafe { GetCurrentProcessId() } {
        return Err(KillError::Refused);
    }

    let access = PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE;
    let handle = match unsafe { OpenProcess(access, false, pid) } {
        Ok(handle) => handle,
        Err(error) => {
            let code = win32_code(&error);
            // ERROR_INVALID_PARAMETER means the PID no longer exists.
            return Err(if code == 87 {
                KillError::AlreadyExited
            } else {
                KillError::Open(code)
            });
        }
    };

    let result = terminate_with_handle(handle, expected_start_time);
    let _ = unsafe { CloseHandle(handle) };
    result
}

fn terminate_with_handle(handle: HANDLE, expected_start_time: u64) -> Result<(), KillError> {
    unsafe {
        if WaitForSingleObject(handle, 0) == WAIT_OBJECT_0 {
            return Err(KillError::AlreadyExited);
        }

        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user)
            .map_err(|error| KillError::QueryTimes(win32_code(&error)))?;

        if filetime_to_unix_seconds(creation) != expected_start_time {
            return Err(if WaitForSingleObject(handle, 0) == WAIT_OBJECT_0 {
                KillError::AlreadyExited
            } else {
                KillError::StartTimeMismatch
            });
        }

        TerminateProcess(handle, 1).map_err(|error| KillError::Terminate(win32_code(&error)))?;

        match WaitForSingleObject(handle, TERMINATE_WAIT_MS) {
            WAIT_OBJECT_0 => Ok(()),
            WAIT_TIMEOUT => Err(KillError::TimedOut),
            WAIT_FAILED => Err(KillError::WaitFailed),
            _ => Err(KillError::WaitFailed),
        }
    }
}

/// Wraps an executable path in quotes for a `Run` registry command line.
pub fn quote_command(path: &str) -> String {
    format!("\"{path}\"")
}

/// Builds the `Run` value data for the currently running executable.
pub fn autostart_command() -> Result<String, String> {
    let exe = std::env::current_exe()
        .map_err(|error| format!("Could not determine executable path: {error}"))?;
    Ok(quote_command(&exe.to_string_lossy()))
}

/// Returns whether our `Run` entry exists and points at this executable.
pub fn autostart_enabled() -> Result<bool, String> {
    let expected = autostart_command()?;
    let current = read_run_value(AUTOSTART_VALUE_NAME)?;
    Ok(current.as_deref() == Some(expected.as_str()))
}

/// Adds, updates, or removes our `Run` entry.
pub fn set_autostart(enabled: bool) -> Result<(), String> {
    let command = autostart_command()?;
    write_run_value(
        AUTOSTART_VALUE_NAME,
        if enabled {
            Some(command.as_str())
        } else {
            None
        },
    )
}

fn registry_error(action: &str, status: WIN32_ERROR) -> String {
    format!("{action} failed (Windows registry error {})", status.0)
}

fn read_run_value(value_name: &str) -> Result<Option<String>, String> {
    let subkey = wide(RUN_KEY);
    let name = wide(value_name);
    let mut key = HKEY::default();

    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            None,
            KEY_QUERY_VALUE,
            &mut key,
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if status != ERROR_SUCCESS {
        return Err(registry_error("reading the startup entry", status));
    }

    let result = (|| {
        let mut value_type = REG_VALUE_TYPE::default();
        let mut size = 0u32;
        let status = unsafe {
            RegQueryValueExW(
                key,
                PCWSTR(name.as_ptr()),
                None,
                Some(&mut value_type),
                None,
                Some(&mut size),
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if status != ERROR_SUCCESS {
            return Err(registry_error("reading the startup entry", status));
        }

        let mut buffer = vec![0u8; size as usize];
        let mut read_size = size;
        let status = unsafe {
            RegQueryValueExW(
                key,
                PCWSTR(name.as_ptr()),
                None,
                Some(&mut value_type),
                Some(buffer.as_mut_ptr()),
                Some(&mut read_size),
            )
        };
        if status != ERROR_SUCCESS {
            return Err(registry_error("reading the startup entry", status));
        }
        if value_type != REG_SZ && value_type != REG_EXPAND_SZ {
            return Err("the startup entry has an unexpected registry value type".to_string());
        }

        let bytes = &buffer[..(read_size as usize).min(buffer.len())];
        let mut units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&chunk| u16::from_le_bytes(chunk))
            .collect();
        if let Some(end) = units.iter().position(|&unit| unit == 0) {
            units.truncate(end);
        }
        if units.is_empty() {
            Ok(None)
        } else {
            Ok(Some(String::from_utf16_lossy(&units)))
        }
    })();

    let _ = unsafe { RegCloseKey(key) };
    result
}

fn write_run_value(value_name: &str, command: Option<&str>) -> Result<(), String> {
    let subkey = wide(RUN_KEY);
    let name = wide(value_name);
    let mut key = HKEY::default();

    if let Some(command) = command {
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey.as_ptr()),
                None,
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE | KEY_QUERY_VALUE,
                None,
                &mut key,
                None,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(registry_error("opening the startup key", status));
        }

        let data: Vec<u8> = command
            .encode_utf16()
            .chain(std::iter::once(0))
            .flat_map(u16::to_le_bytes)
            .collect();
        let status = unsafe {
            RegSetValueExW(
                key,
                PCWSTR(name.as_ptr()),
                None,
                REG_SZ,
                Some(data.as_slice()),
            )
        };
        let _ = unsafe { RegCloseKey(key) };
        if status != ERROR_SUCCESS {
            return Err(registry_error("writing the startup entry", status));
        }
        Ok(())
    } else {
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey.as_ptr()),
                None,
                KEY_SET_VALUE,
                &mut key,
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        if status != ERROR_SUCCESS {
            return Err(registry_error("opening the startup key", status));
        }

        let status = unsafe { RegDeleteValueW(key, PCWSTR(name.as_ptr())) };
        let _ = unsafe { RegCloseKey(key) };
        if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(registry_error("removing the startup entry", status))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Child, Command, Stdio};
    use std::time::Duration;
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, RefreshKind, System};

    struct ChildGuard(Child);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn spawn_sleeper() -> ChildGuard {
        let child = Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn ping helper");
        ChildGuard(child)
    }

    fn process_start_time(pid: u32) -> u64 {
        let mut system = System::new_with_specifics(
            RefreshKind::nothing().with_processes(ProcessRefreshKind::nothing()),
        )
        .expect("create sysinfo instance");
        let pids = [Pid::from_u32(pid)];
        for _ in 0..20 {
            system.refresh_processes_specifics(
                ProcessesToUpdate::Some(&pids),
                true,
                ProcessRefreshKind::nothing(),
            );
            if let Some(process) = system.process(Pid::from_u32(pid)) {
                return process.start_time();
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("helper process {pid} did not appear in sysinfo");
    }

    #[test]
    fn quotes_command_for_run_key() {
        assert_eq!(
            quote_command(r"C:\Program Files\VRAM Monitor\vram-monitor.exe"),
            "\"C:\\Program Files\\VRAM Monitor\\vram-monitor.exe\""
        );
    }

    #[test]
    fn refuses_own_process_and_system_pids() {
        let own_pid = unsafe { GetCurrentProcessId() };
        assert_eq!(terminate_verified(0, 0), Err(KillError::Refused));
        assert_eq!(terminate_verified(4, 0), Err(KillError::Refused));
        assert_eq!(terminate_verified(own_pid, 0), Err(KillError::Refused));
    }

    #[test]
    fn terminates_only_when_start_time_matches() {
        let mut helper = spawn_sleeper();
        let pid = helper.0.id();
        let start_time = process_start_time(pid);

        // A mismatched identity must leave the process alive.
        let wrong_start = start_time.wrapping_sub(1);
        assert_eq!(
            terminate_verified(pid, wrong_start),
            Err(KillError::StartTimeMismatch)
        );
        assert!(
            helper.0.try_wait().expect("query helper").is_none(),
            "helper should still be running after a rejected termination"
        );

        terminate_verified(pid, start_time).expect("terminate helper with matching start time");
        let status = helper.0.wait().expect("reap helper");
        assert!(!status.success() || status.code().is_some());
    }

    #[test]
    fn run_value_round_trip_uses_isolated_name() {
        let value_name = format!("VramMonitor__unit_test_{}", std::process::id());
        let _ = write_run_value(&value_name, None);

        assert_eq!(read_run_value(&value_name), Ok(None));
        write_run_value(&value_name, Some("\"C:\\Test Path\\app.exe\"")).expect("write test value");
        assert_eq!(
            read_run_value(&value_name),
            Ok(Some("\"C:\\Test Path\\app.exe\"".to_string()))
        );
        write_run_value(&value_name, None).expect("delete test value");
        assert_eq!(read_run_value(&value_name), Ok(None));
    }
}
