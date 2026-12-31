//! Small wrappers around Windows calls.

use std::{env, mem, ptr};

use anyhow::{bail, ensure, Result};
use windows_sys::core::{w, PCWSTR};
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Security::Cryptography::{BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE};
use winreg::RegKey;

const INSTANCE_NAME: PCWSTR = w!("VpkEditorTray");
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "VpkEditor";
/// `ShellExecuteW` reports success with any value above this.
const SHELL_ERROR_LIMIT: isize = 32;

pub fn to_wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// False if another copy is already running. The claim lasts until this process ends.
pub fn claim_single_instance() -> bool {
    // SAFETY: the name is a static null-terminated string.
    unsafe {
        CreateMutexW(ptr::null(), 0, INSTANCE_NAME);
        GetLastError() != ERROR_ALREADY_EXISTS
    }
}

pub fn starts_with_windows() -> bool {
    let command = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(RUN_KEY, KEY_READ)
        .and_then(|key| key.get_value::<String, _>(RUN_VALUE));
    // An entry for a copy of the app that was moved or deleted does not count.
    command.is_ok_and(|command| start_command().is_ok_and(|own| own.eq_ignore_ascii_case(&command)))
}

pub fn set_starts_with_windows(enabled: bool) -> Result<()> {
    let (key, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey_with_flags(RUN_KEY, KEY_SET_VALUE)?;
    if enabled {
        key.set_value(RUN_VALUE, &start_command()?)?;
    } else {
        key.delete_value(RUN_VALUE)?;
    }
    Ok(())
}

fn start_command() -> Result<String> {
    Ok(format!("\"{}\"", env::current_exe()?.display()))
}

pub fn is_cs2_running() -> bool {
    // SAFETY: the entry is a plain struct whose size is set as required, and the handle is closed once.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return false;
        }
        let mut entry: PROCESSENTRY32W = mem::zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut has_entry = Process32FirstW(snapshot, &raw mut entry) != 0;
        let mut found = false;
        while has_entry && !found {
            let name = entry.szExeFile.split(|&unit| unit == 0).next();
            found = String::from_utf16_lossy(name.unwrap_or_default()).eq_ignore_ascii_case("cs2.exe");
            has_entry = Process32NextW(snapshot, &raw mut entry) != 0;
        }
        CloseHandle(snapshot);
        found
    }
}

pub fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    // SAFETY: writes exactly N bytes into the buffer.
    let status = unsafe {
        BCryptGenRandom(ptr::null_mut(), bytes.as_mut_ptr(), N as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG)
    };
    ensure!(status == 0, "Windows could not make a random number.");
    Ok(bytes)
}

pub fn open_in_browser(url: &str) -> Result<()> {
    ensure!(url.starts_with("https://"), "Refused to open {url}");
    let url_wide = to_wide(url);
    // SAFETY: both strings are null-terminated and outlive the call.
    let result = unsafe {
        ShellExecuteW(ptr::null_mut(), w!("open"), url_wide.as_ptr(), ptr::null(), ptr::null(), SW_SHOWNORMAL)
    };
    if result as isize <= SHELL_ERROR_LIMIT {
        bail!("Your browser could not be opened. Open this link yourself: {url}");
    }
    Ok(())
}
