//! The menu behind the icon.

use std::ptr;

use windows_sys::Win32::Foundation::{HWND, POINT};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, PostMessageW, SetForegroundWindow,
    TrackPopupMenu, HMENU, MENU_ITEM_FLAGS, MF_CHECKED, MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING,
    TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_NULL,
};

use super::{Action, View};
use crate::messages::describe;
use crate::storage::{Settings, UpdateMode};
use crate::updater::PackStatus;
use crate::windows;

const UPDATE_MODES: [(&str, UpdateMode); 3] = [
    ("Update automatically", UpdateMode::Automatic),
    ("Ask me first", UpdateMode::Ask),
    ("Off", UpdateMode::Off),
];

pub struct Menu {
    handle: HMENU,
    is_owned: bool,
}

impl Menu {
    fn new() -> Self {
        // SAFETY: has no preconditions.
        Self { handle: unsafe { CreatePopupMenu() }, is_owned: true }
    }

    fn append(&self, flags: MENU_ITEM_FLAGS, id: usize, text: &str) {
        // A single ampersand would underline the next letter instead of being shown.
        let text = windows::to_wide(&text.replace('&', "&&"));
        // SAFETY: the menu is alive and Windows copies the text.
        unsafe { AppendMenuW(self.handle, MF_STRING | flags, id, text.as_ptr()) };
    }

    fn add_label(&self, text: &str) {
        self.append(MF_GRAYED, 0, text);
    }

    /// An item's id is its position in `actions`, counted from 1.
    fn add_action(&self, actions: &mut Vec<Action>, text: &str, is_checked: bool, action: Action) {
        actions.push(action);
        self.append(if is_checked { MF_CHECKED } else { 0 }, actions.len(), text);
    }

    fn add_submenu(&self, text: &str, mut submenu: Menu) {
        self.append(MF_POPUP, submenu.handle as usize, text);
        // The parent menu destroys it from now on.
        submenu.is_owned = false;
    }

    fn add_separator(&self) {
        // SAFETY: the menu is alive, and a separator has no text.
        unsafe { AppendMenuW(self.handle, MF_SEPARATOR, 0, ptr::null()) };
    }

    /// Shows the menu and returns the index of the action the player picks.
    pub fn pick(self, window: HWND) -> Option<usize> {
        let mut cursor = POINT::default();
        // SAFETY: the menu and window are alive, and this is the window's thread.
        let picked = unsafe {
            GetCursorPos(&raw mut cursor);
            // Windows only closes the menu on a click elsewhere with this call before and the message after it.
            SetForegroundWindow(window);
            let flags = TPM_RETURNCMD | TPM_RIGHTBUTTON;
            let picked = TrackPopupMenu(self.handle, flags, cursor.x, cursor.y, 0, window, ptr::null());
            PostMessageW(window, WM_NULL, 0, 0);
            picked
        };
        usize::try_from(picked).ok()?.checked_sub(1)
    }
}

impl Drop for Menu {
    fn drop(&mut self) {
        if self.is_owned {
            // SAFETY: nothing else destroys an owned menu.
            unsafe { DestroyMenu(self.handle) };
        }
    }
}

pub fn build(view: &View, settings: &Settings, starts_with_windows: bool) -> (Menu, Vec<Action>) {
    let menu = Menu::new();
    let mut actions = Vec::new();
    if let Some(problem) = view.problem {
        menu.add_label(problem);
    } else if view.packs.is_empty() {
        menu.add_label("No build of yours found in CS2");
    }
    for pack in &view.packs {
        let submenu = build_pack_menu(&mut actions, view, settings, pack);
        menu.add_submenu(&format!("{}: {}", pack.name, describe(&pack.state)), submenu);
    }

    menu.add_separator();
    menu.add_action(&mut actions, "Open Build History", false, Action::OpenBuildHistory);
    menu.add_action(&mut actions, "Start with Windows", starts_with_windows, Action::ToggleStartWithWindows);
    if view.is_signed_in {
        menu.add_action(&mut actions, "Sign out", false, Action::SignOut);
    } else {
        menu.add_action(&mut actions, "Sign in", false, Action::SignIn);
    }
    menu.add_action(&mut actions, "Quit", false, Action::Quit);
    (menu, actions)
}

fn build_pack_menu(actions: &mut Vec<Action>, view: &View, settings: &Settings, pack: &PackStatus) -> Menu {
    let menu = Menu::new();
    menu.add_action(actions, "Update now", false, Action::UpdateNow(pack.workshop_id));
    menu.add_separator();
    let current_mode = settings.update_mode(pack.workshop_id);
    for (text, mode) in UPDATE_MODES {
        menu.add_action(actions, text, mode == current_mode, Action::SetUpdateMode(pack.workshop_id, mode));
    }

    let mut targets =
        view.copy_targets.iter().filter(|target| pack.pack_id.as_ref() != Some(&target.pack_id)).peekable();
    if targets.peek().is_some() {
        let submenu = Menu::new();
        for target in targets {
            let has_build = |other: &PackStatus| other.pack_id.as_ref() == Some(&target.pack_id);
            let action = Action::CopyChanges {
                from_id: pack.workshop_id,
                target: target.clone(),
                replaces_build: view.packs.iter().any(has_build),
            };
            submenu.add_action(actions, &target.name, false, action);
        }
        menu.add_separator();
        menu.add_submenu("Copy my changes to", submenu);
    }
    menu
}
