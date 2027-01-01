//! The background thread that owns the updater and reports to the tray.

use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW;

use super::{lock, Action, App, Command, Notification, View, VIEW_CHANGED};
use crate::api::{self, ApiClient, ApiError};
use crate::messages::announce;
use crate::updater::{Notice, PackState, PackStatus, Updater};
use crate::{sign_in, steam, storage, windows};

const POLL_INTERVAL: Duration = Duration::from_secs(10);
const ACTIVE_POLL_INTERVAL: Duration = Duration::from_secs(3);
/// Time between two servers is short. Nothing goes to the site while a build waits for it.
const SWAP_POLL_INTERVAL: Duration = Duration::from_secs(1);
const IDLE_POLL_INTERVAL: Duration = Duration::from_secs(5 * 60);
const VERSION_CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
const SIGN_IN_PROMPT: &str = "Sign in to keep your build up to date";

/// Changes what the tray shows, from any thread.
#[derive(Clone, Copy)]
struct Reporter {
    app: &'static App,
    window: isize,
}

impl Reporter {
    fn change_view(self, change: impl FnOnce(&mut View)) {
        change(&mut lock(&self.app.view));
        // SAFETY: posting to a window that is gone only fails.
        unsafe { PostMessageW(self.window as HWND, VIEW_CHANGED, 0, 0) };
    }

    fn notify(self, notification: Notification) {
        self.change_view(|view| view.notifications.push(notification));
    }

    fn show_signed_out(self) {
        self.change_view(|view| {
            view.is_signed_in = false;
            view.problem = Some(SIGN_IN_PROMPT);
            view.packs.clear();
        });
    }
}

struct Worker {
    reporter: Reporter,
    updater: Option<Updater<ApiClient>>,
    version_check_due: Instant,
    is_version_stopped: bool,
    sign_in_attempt: u32,
}

pub fn start(app: &'static App, window: HWND, commands: Receiver<Command>) {
    let mut worker = Worker {
        reporter: Reporter { app, window: window as isize },
        updater: None,
        version_check_due: Instant::now(),
        is_version_stopped: false,
        sign_in_attempt: 0,
    };
    thread::spawn(move || worker.run(&commands));
}

/// Takes effect at once, even while the worker waits for the site or downloads a build.
pub fn sign_out(app: &'static App, window: HWND) -> Result<()> {
    let key = storage::load_key();
    storage::delete_key()?;
    let reporter = Reporter { app, window: window as isize };
    reporter.show_signed_out();
    // Only fails while the app is closing.
    let _ = app.commands.send(Command::SignedOut);
    if let Some(key) = key {
        thread::spawn(move || end_key(reporter, key));
    }
    Ok(())
}

fn end_key(reporter: Reporter, key: String) {
    let result = ApiClient::new(&storage::api_url(), Some(key)).sign_out();
    // A key the site no longer knows is as signed out as it gets.
    if result.is_err_and(|error| error.downcast_ref() != Some(&ApiError::SignedOut)) {
        reporter.notify(Notification::new(
            "Signed out on this PC only",
            "The site could not be reached. Sign this PC out on your Account page.",
        ));
    }
}

impl Worker {
    fn run(&mut self, commands: &Receiver<Command>) {
        if storage::load_key().is_none() {
            self.notify_about(vec![Notice::SignedOut]);
        }
        loop {
            self.check_version();
            if self.updater.is_none() {
                self.set_up();
            }
            let wait = self.tick();
            match commands.recv_timeout(wait) {
                Ok(command) => self.handle(command),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    /// The site can stop a version that turned out to be harmful.
    fn check_version(&mut self) {
        if self.version_check_due > Instant::now() {
            return;
        }
        self.version_check_due = Instant::now() + VERSION_CHECK_INTERVAL;
        if let Ok(minimum) = ApiClient::new(&storage::api_url(), None).minimum_version() {
            self.is_version_stopped =
                minimum.is_some_and(|minimum| api::is_older_version(env!("CARGO_PKG_VERSION"), &minimum));
        }
        if self.is_version_stopped {
            self.updater = None;
        }
    }

    fn set_up(&mut self) {
        let key = storage::load_key();
        let is_signed_in = key.is_some();
        let library = steam::find_library();
        let problem = if self.is_version_stopped {
            Some("This version is too old. Get the new one from the site.")
        } else if library.is_none() {
            Some("CS2 was not found on this PC")
        } else if !is_signed_in {
            Some(SIGN_IN_PROMPT)
        } else {
            None
        };
        self.reporter.change_view(|view| {
            view.is_signed_in = is_signed_in;
            view.problem = problem;
            view.packs.clear();
        });

        if let (None, Some(library)) = (problem, library) {
            let reporter = self.reporter;
            let on_download = move |workshop_id, percent| {
                reporter.change_view(|view| {
                    if let Some(pack) = view.packs.iter_mut().find(|pack| pack.workshop_id == workshop_id) {
                        pack.state = PackState::Downloading(percent);
                    }
                });
            };
            let client = ApiClient::new(&storage::api_url(), key);
            self.updater = Some(Updater::new(client, library, on_download));
        }
    }

    /// Returns how long to wait before the next tick.
    fn tick(&mut self) -> Duration {
        let Some(updater) = &mut self.updater else { return IDLE_POLL_INTERVAL };
        let settings = lock(&self.reporter.app.settings).clone();
        let packs = updater.tick(&settings);
        if storage::load_key().is_none() {
            // The player signed out during the tick, so what it found no longer matters.
            self.updater = None;
            return Duration::ZERO;
        }
        let notices = updater.take_notices();
        let is_signed_in = !updater.is_signed_out();
        let wait = poll_interval(&packs);
        self.reporter.change_view(|view| {
            view.packs = packs;
            view.is_signed_in = is_signed_in;
        });
        self.notify_about(notices);
        wait
    }

    fn notify_about(&self, notices: Vec<Notice>) {
        if notices.is_empty() {
            return;
        }
        let is_cs2_running = windows::is_cs2_running();
        let notifications = notices.into_iter().map(|notice| {
            let (title, text) = announce(&notice, is_cs2_running);
            let action = match notice {
                Notice::SignedOut => Some(Action::SignIn),
                Notice::UpdateReady { workshop_id, .. } => Some(Action::UpdateNow(workshop_id)),
                Notice::NeedsSite { .. } => Some(Action::OpenBuildHistory),
                Notice::Updated { .. } => None,
            };
            Notification { title, text, action }
        });
        self.reporter.change_view(|view| view.notifications.extend(notifications));
    }

    fn handle(&mut self, command: Command) {
        match command {
            Command::UpdateNow(workshop_id) => {
                if let Some(updater) = &mut self.updater {
                    updater.update_now(workshop_id);
                }
            }
            Command::SignIn => self.start_sign_in(),
            Command::SignInFinished { attempt, result } => self.finish_sign_in(attempt, result),
            Command::SignedOut => self.updater = None,
            Command::SettingsChanged => {}
        }
    }

    fn start_sign_in(&mut self) {
        self.sign_in_attempt += 1;
        let attempt = self.sign_in_attempt;
        let commands = self.reporter.app.commands.clone();
        thread::spawn(move || {
            let result = sign_in::sign_in(&storage::api_url(), &storage::site_url());
            // Only fails while the app is closing.
            let _ = commands.send(Command::SignInFinished { attempt, result });
        });
    }

    fn finish_sign_in(&mut self, attempt: u32, result: Result<String>) {
        match result.and_then(|key| storage::save_key(&key)) {
            Ok(()) => {
                // Attempts that are still open no longer matter.
                self.sign_in_attempt += 1;
                self.updater = None;
            }
            Err(error) if attempt == self.sign_in_attempt => {
                self.reporter.notify(Notification::new("You are not signed in", error.to_string()));
            }
            Err(_) => {}
        }
    }
}

fn poll_interval(packs: &[PackStatus]) -> Duration {
    let (waiting, others): (Vec<_>, Vec<_>) = packs.iter().partition(|pack| pack.state.is_waiting_to_swap());
    if others.iter().any(|pack| pack.state.is_active()) {
        ACTIVE_POLL_INTERVAL
    } else if waiting.is_empty() {
        POLL_INTERVAL
    } else {
        SWAP_POLL_INTERVAL
    }
}
