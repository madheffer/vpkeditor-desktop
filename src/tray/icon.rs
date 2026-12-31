//! The icon next to the clock, with its tooltip and notifications.

use std::ptr;

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NIM_SETVERSION, NOTIFYICONDATAW, NOTIFYICONDATAW_0, NOTIFYICON_VERSION_4,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, LoadImageW, IMAGE_ICON, SM_CXSMICON, SM_CYSMICON,
};

use super::{APP_NAME, ICON_MESSAGE};

/// Set in build.rs.
const ICON_RESOURCE_ID: usize = 1;

pub fn add(window: HWND) {
    let mut data = icon_data(window);
    data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP;
    data.uCallbackMessage = ICON_MESSAGE;
    copy_truncated(APP_NAME, &mut data.szTip);
    // SAFETY: the icon is a resource of this exe, and Windows copies the data.
    unsafe {
        let (width, height) = (GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON));
        let instance = GetModuleHandleW(ptr::null());
        data.hIcon = LoadImageW(instance, ICON_RESOURCE_ID as _, IMAGE_ICON, width, height, 0);
        Shell_NotifyIconW(NIM_ADD, &raw const data);
        data.Anonymous = NOTIFYICONDATAW_0 { uVersion: NOTIFYICON_VERSION_4 };
        Shell_NotifyIconW(NIM_SETVERSION, &raw const data);
    }
}

pub fn remove(window: HWND) {
    let data = icon_data(window);
    // SAFETY: Windows only reads the data.
    unsafe { Shell_NotifyIconW(NIM_DELETE, &raw const data) };
}

pub fn set_tooltip(window: HWND, text: &str) {
    let mut data = icon_data(window);
    data.uFlags = NIF_TIP | NIF_SHOWTIP;
    copy_truncated(text, &mut data.szTip);
    // SAFETY: Windows copies the data.
    unsafe { Shell_NotifyIconW(NIM_MODIFY, &raw const data) };
}

pub fn show_notification(window: HWND, title: &str, text: &str) {
    let mut data = icon_data(window);
    data.uFlags = NIF_INFO;
    copy_truncated(title, &mut data.szInfoTitle);
    copy_truncated(text, &mut data.szInfo);
    // SAFETY: Windows copies the data.
    unsafe { Shell_NotifyIconW(NIM_MODIFY, &raw const data) };
}

fn icon_data(window: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: window,
        uID: 1,
        ..Default::default()
    }
}

/// Leaves the buffer null-terminated and never cuts a character in half.
fn copy_truncated(text: &str, buffer: &mut [u16]) {
    let mut length = 0;
    for character in text.chars() {
        let end = length + character.len_utf16();
        if end >= buffer.len() {
            break;
        }
        character.encode_utf16(&mut buffer[length..end]);
        length = end;
    }
    buffer[length..].fill(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_text_is_cut_between_characters() {
        let copy = |text| {
            let mut buffer = [u16::MAX; 4];
            copy_truncated(text, &mut buffer);
            String::from_utf16(&buffer).unwrap()
        };
        assert_eq!(copy("ab"), "ab\0\0");
        assert_eq!(copy("abcdef"), "abc\0");
        assert_eq!(copy("ab😀"), "ab\0\0");
    }
}
