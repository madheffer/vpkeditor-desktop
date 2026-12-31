//! Keeps a player's build in CS2 up to date with its server pack. The site makes the builds; this installs them.

#![cfg_attr(not(test), windows_subsystem = "windows")]

mod api;
mod messages;
mod pack_folder;
mod sign_in;
mod steam;
mod storage;
mod tray;
mod updater;
mod vdf;
mod vpk;
mod windows;

use std::time::{Duration, Instant};
use std::{env, process, thread};

use anyhow::{bail, ensure, Context, Result};
use windows_sys::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};

use crate::api::ApiClient;
use crate::storage::Settings;
use crate::updater::Updater;

const POLL_INTERVAL: Duration = Duration::from_secs(2);
const HELP: &str = "vpkeditor                      show the icon next to the clock
vpkeditor once                 look at every pack once, finish what is due, and stop
vpkeditor update <id>          the same, and update this workshop id without asking
vpkeditor copy <id> <pack>     put one pack's changes onto another pack (gfl, mapeadores, ...)
vpkeditor signin               sign in through the browser";

fn main() {
    let arguments: Vec<String> = env::args().skip(1).collect();
    if arguments.is_empty() {
        tray::run();
        return;
    }
    // SAFETY: only connects the output to the terminal that started the app.
    unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
    let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    if let Err(error) = run_command(&arguments) {
        eprintln!("{error}");
        process::exit(1);
    }
}

fn run_command(arguments: &[&str]) -> Result<()> {
    match arguments {
        ["once"] => update_packs(|_| Ok(())),
        ["update", id] => {
            let workshop_id = parse_id(id)?;
            update_packs(|updater| {
                updater.update_now(workshop_id);
                Ok(())
            })
        }
        ["copy", id, pack] => {
            let workshop_id = parse_id(id)?;
            update_packs(|updater| updater.copy_changes(workshop_id, pack))
        }
        ["signin"] => {
            storage::save_key(&sign_in::sign_in(&storage::api_url(), &storage::site_url())?)?;
            println!("Signed in.");
            Ok(())
        }
        _ => bail!("{HELP}"),
    }
}

fn parse_id(text: &str) -> Result<u64> {
    text.parse().context("The workshop id has to be a number.")
}

/// Runs until nothing is left to do.
fn update_packs(prepare: impl FnOnce(&mut Updater<ApiClient>) -> Result<()>) -> Result<()> {
    ensure!(windows::claim_single_instance(), "VPK Editor is already running. Quit it from its icon first.");
    let library = steam::find_library().context("CS2 was not found on this PC.")?;
    let key = storage::load_key().context("Sign in first: vpkeditor signin")?;
    let settings = Settings::load();
    let mut updater = Updater::new(ApiClient::new(&storage::api_url(), Some(key)), library, |_, _| {});
    updater.tick(&settings);
    prepare(&mut updater)?;

    let started = Instant::now();
    let mut previous = Vec::new();
    loop {
        let packs = updater.tick(&settings);
        let has_changed = packs != previous;
        if has_changed {
            for pack in &packs {
                let seconds = started.elapsed().as_secs_f32();
                println!("{seconds:>5.1}s  {}: {}", pack.name, messages::describe(&pack.state));
            }
        }
        for notice in updater.take_notices() {
            let (title, text) = messages::announce(&notice, windows::is_cs2_running());
            println!("        {title}. {text}");
        }
        // The first look after Steam wrote something only takes note of it, so one more has to agree.
        if !has_changed && !packs.iter().any(|pack| pack.state.is_active()) {
            return Ok(());
        }
        previous = packs;
        thread::sleep(POLL_INTERVAL);
    }
}
