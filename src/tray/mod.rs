//! The whole interface: an icon, its menu, and notifications. A worker thread does everything that takes time.

mod icon;
mod menu;
mod worker;

use std::ptr;
use std::sync::mpsc::{self, Sender};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use anyhow::Result;
use windows_sys::core::{w, PCWSTR};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{NIN_BALLOONUSERCLICK, NIN_SELECT};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowW, GetMessageW, MessageBoxW,
    PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW, TranslateMessage, IDYES,
    MB_ICONQUESTION, MB_SETFOREGROUND, MB_YESNO, MSG, WM_APP, WM_CONTEXTMENU, WM_DESTROY, WNDCLASSW,
};

use crate::messages::describe;
use crate::storage::{self, Settings, UpdateMode};
use crate::updater::{PackState, PackStatus};
use crate::windows;

const APP_NAME: &str = "VPK Editor";
const WINDOW_TITLE: PCWSTR = w!("VPK Editor");
const WINDOW_CLASS: PCWSTR = w!("VpkEditorTray");
const ICON_MESSAGE: u32 = WM_APP + 1;
const VIEW_CHANGED: u32 = WM_APP + 2;
const STARTED_AGAIN: u32 = WM_APP + 3;

/// What the worker should do for the player.
enum Command {
    UpdateNow(u64),
    CopyChanges { from_id: u64, to_pack: String },
    SignIn,
    SignInFinished { attempt: u32, result: Result<String> },
    SignOut,
    SettingsChanged,
}

/// What a click in the menu or on a notification does.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Action {
    ShowMenu,
    UpdateNow(u64),
    SetUpdateMode(u64, UpdateMode),
    CopyChanges { from_id: u64, target: CopyTarget, replaces_build: bool },
    OpenBuildHistory,
    SignIn,
    SignOut,
    ToggleStartWithWindows,
    Quit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CopyTarget {
    pack_id: String,
    name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Notification {
    title: String,
    text: String,
    action: Option<Action>,
}

impl Notification {
    fn new(title: &str, text: impl Into<String>) -> Self {
        Self { title: title.into(), text: text.into(), action: None }
    }

    /// Windows does not say which of several notifications was clicked, so a batch becomes one.
    fn combine(mut batch: Vec<Self>) -> Option<Self> {
        if batch.len() < 2 {
            return batch.pop();
        }
        let titles: Vec<_> = batch.into_iter().map(|notification| notification.title).collect();
        Some(Self { title: APP_NAME.into(), text: titles.join("\n"), action: Some(Action::ShowMenu) })
    }
}

/// What the worker last reported.
#[derive(Default)]
struct View {
    packs: Vec<PackStatus>,
    copy_targets: Vec<CopyTarget>,
    is_signed_in: bool,
    problem: Option<&'static str>,
    notifications: Vec<Notification>,
}

impl View {
    fn tooltip(&self) -> String {
        let packs = self.packs.iter().map(|pack| format!("{}: {}", pack.name, describe(&pack.state)));
        let lines = [APP_NAME.to_string()].into_iter().chain(self.problem.map(str::to_string)).chain(packs);
        lines.collect::<Vec<_>>().join("\n")
    }
}

struct App {
    view: Mutex<View>,
    settings: Mutex<Settings>,
    commands: Sender<Command>,
    notification_action: Mutex<Option<Action>>,
}

static APP: OnceLock<App> = OnceLock::new();

fn app() -> &'static App {
    APP.get().expect("the app is set before its window exists")
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs until the player quits.
pub fn run() {
    if !windows::claim_single_instance() {
        // SAFETY: the class name is a static null-terminated string, and a missing window is allowed.
        unsafe { PostMessageW(FindWindowW(WINDOW_CLASS, ptr::null()), STARTED_AGAIN, 0, 0) };
        return;
    }
    let (sender, receiver) = mpsc::channel();
    let app = APP.get_or_init(|| App {
        view: Mutex::default(),
        settings: Mutex::new(Settings::load()),
        commands: sender,
        notification_action: Mutex::default(),
    });
    // SAFETY: this thread creates the window and handles all of its messages.
    unsafe {
        let window = create_window();
        icon::add(window);
        worker::start(app, window, receiver);
        let mut message = MSG::default();
        while GetMessageW(&raw mut message, ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&raw const message);
            DispatchMessageW(&raw const message);
        }
        icon::remove(window);
    }
}

/// A hidden window. Windows would not tell a message-only one that the taskbar has restarted.
unsafe fn create_window() -> HWND {
    let instance = GetModuleHandleW(ptr::null());
    let class = WNDCLASSW {
        lpfnWndProc: Some(handle_message),
        hInstance: instance,
        lpszClassName: WINDOW_CLASS,
        ..Default::default()
    };
    RegisterClassW(&raw const class);
    CreateWindowExW(
        0,
        WINDOW_CLASS,
        WINDOW_TITLE,
        0,
        0,
        0,
        0,
        0,
        ptr::null_mut(),
        ptr::null_mut(),
        instance,
        ptr::null(),
    )
}

unsafe extern "system" fn handle_message(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    static TASKBAR_CREATED: OnceLock<u32> = OnceLock::new();
    let taskbar_created = *TASKBAR_CREATED.get_or_init(|| RegisterWindowMessageW(w!("TaskbarCreated")));
    match message {
        ICON_MESSAGE => match lparam as u32 & 0xFFFF {
            WM_CONTEXTMENU | NIN_SELECT => run_action(window, Action::ShowMenu),
            NIN_BALLOONUSERCLICK => {
                let action = lock(&app().notification_action).take();
                if let Some(action) = action {
                    run_action(window, action);
                }
            }
            _ => {}
        },
        VIEW_CHANGED => show_view(window),
        STARTED_AGAIN => {
            let text = "Click its icon next to the clock.";
            notify(window, Notification::new("VPK Editor is already running", text));
        }
        WM_DESTROY => PostQuitMessage(0),
        _ if message == taskbar_created => icon::add(window),
        _ => return DefWindowProcW(window, message, wparam, lparam),
    }
    0
}

fn show_view(window: HWND) {
    let (tooltip, notifications) = {
        let mut view = lock(&app().view);
        (view.tooltip(), std::mem::take(&mut view.notifications))
    };
    icon::set_tooltip(window, &tooltip);
    if let Some(notification) = Notification::combine(notifications) {
        notify(window, notification);
    }
}

fn notify(window: HWND, notification: Notification) {
    icon::show_notification(window, &notification.title, &notification.text);
    *lock(&app().notification_action) = notification.action;
}

fn run_action(window: HWND, action: Action) {
    let app = app();
    let send = |command| {
        // Only fails while the app is closing.
        let _ = app.commands.send(command);
    };
    match action {
        Action::ShowMenu => {
            let (menu, actions) =
                menu::build(&lock(&app.view), &lock(&app.settings), windows::starts_with_windows());
            if let Some(action) = menu.pick(window).and_then(|index| actions.into_iter().nth(index)) {
                run_action(window, action);
            }
        }
        Action::UpdateNow(workshop_id) => {
            let mut view = lock(&app.view);
            if let Some(pack) = view.packs.iter_mut().find(|pack| pack.workshop_id == workshop_id) {
                pack.state = PackState::Checking;
            }
            send(Command::UpdateNow(workshop_id));
        }
        Action::SetUpdateMode(workshop_id, mode) => {
            let mut settings = lock(&app.settings);
            settings.packs.insert(workshop_id, mode);
            report_error(window, "Your choice was not saved", settings.save());
            send(Command::SettingsChanged);
        }
        Action::CopyChanges { from_id, target, replaces_build } => {
            if !replaces_build || confirm_replacing(window, &target.name) {
                send(Command::CopyChanges { from_id, to_pack: target.pack_id });
            }
        }
        Action::OpenBuildHistory => {
            let url = format!("{}/builds", storage::site_url());
            report_error(window, "The site was not opened", windows::open_in_browser(&url));
        }
        Action::SignIn => send(Command::SignIn),
        Action::SignOut => send(Command::SignOut),
        Action::ToggleStartWithWindows => {
            let result = windows::set_starts_with_windows(!windows::starts_with_windows());
            report_error(window, "Start with Windows was not changed", result);
        }
        Action::Quit => {
            // SAFETY: called on the thread that owns the window.
            unsafe { DestroyWindow(window) };
        }
    }
}

fn report_error(window: HWND, title: &str, result: Result<()>) {
    if let Err(error) = result {
        notify(window, Notification::new(title, error.to_string()));
    }
}

fn confirm_replacing(window: HWND, pack_name: &str) -> bool {
    let question = windows::to_wide(&format!(
        "This replaces your {pack_name} build in CS2 with the changes from this one. Continue?"
    ));
    let style = MB_YESNO | MB_ICONQUESTION | MB_SETFOREGROUND;
    // SAFETY: both strings are null-terminated and outlive the call.
    unsafe { MessageBoxW(window, question.as_ptr(), WINDOW_TITLE, style) == IDYES }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn several_notifications_become_one_that_opens_the_menu() {
        let ready = |name: &str, workshop_id| Notification {
            action: Some(Action::UpdateNow(workshop_id)),
            ..Notification::new(name, "Click here.")
        };
        assert_eq!(Notification::combine(vec![]), None);
        assert_eq!(Notification::combine(vec![ready("A", 1)]), Some(ready("A", 1)));
        let combined = Notification::combine(vec![ready("A", 1), ready("B", 2)]).unwrap();
        assert_eq!((combined.text.as_str(), combined.action), ("A\nB", Some(Action::ShowMenu)));
    }
}
