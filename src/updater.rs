//! Decides when to ask the site about a pack, and follows a build until it is installed.

use std::collections::{BTreeMap, BTreeSet};
use std::mem;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};

use crate::api::{self, Api, ApiError, BuildStatus, Pack, UpdateRequest, UpdateResponse, UpdateStatus};
use crate::pack_folder::{self, Contents, FileStamp, PackFolder, PackInUse, Snapshot};
use crate::storage::{PackRecord, PendingBuild, Settings, UpdateMode};
use crate::{steam, vpk};

const PACK_LIST_INTERVAL: Duration = Duration::from_secs(10 * 60);
const RETRY_DELAY: Duration = Duration::from_secs(60);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(60 * 60);
/// CS2 lets go of a pack for a moment when it reloads its addons, which is not leaving the server.
const LEFT_SERVER_AFTER: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum PackState {
    #[default]
    Checking,
    Current,
    /// There is a new release, and the player wants to be asked.
    UpdateReady,
    /// Steam has a release the site is still fetching.
    WaitingForSite,
    /// The site is still busy with the player's other builds.
    WaitingForTurn,
    Building(u8),
    Downloading(u8),
    InUse,
    /// The new build is downloaded, and goes in once the player leaves the server.
    Ready,
    Installing,
    /// Only the player can settle this, on the site.
    NeedsSite,
    Failed(String),
    SignedOut,
    Off,
}

impl PackState {
    /// The next step comes by itself.
    pub fn is_active(&self) -> bool {
        self.is_waiting_to_swap() || matches!(self, Self::Checking | Self::Building(_) | Self::Downloading(_))
    }

    /// Only the game decides when the next step comes.
    pub fn is_waiting_to_swap(&self) -> bool {
        matches!(self, Self::Ready | Self::Installing)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackStatus {
    pub workshop_id: u64,
    pub name: String,
    pub state: PackState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    Updated { name: String, skipped: Vec<String> },
    UpdateReady { workshop_id: u64, name: String },
    NeedsSite { name: String, detail: String },
    SignedOut,
}

/// What an answer from the site was about. While this stays the same, there is nothing new to ask.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Situation {
    site_release: Option<String>,
    steam_release: Option<u64>,
    file: Option<FileStamp>,
}

#[derive(Debug)]
struct Pause {
    until: Instant,
    state: PackState,
}

/// What is remembered about a pack only while the app runs.
#[derive(Debug, Default)]
struct Session {
    state: PackState,
    snapshot: Snapshot,
    /// The player pressed Update now, so the update mode does not hold it back.
    requested: bool,
    answer: Option<(Situation, PackState)>,
    pause: Option<Pause>,
    failures: u32,
    unpacked: Option<Vec<PathBuf>>,
    /// Since when the game has left the pack alone.
    free_since: Option<Instant>,
    sha256: Option<(FileStamp, String)>,
}

pub struct Updater<A> {
    api: A,
    library: PathBuf,
    packs: Vec<Pack>,
    pack_list_due: Instant,
    is_signed_out: bool,
    sessions: BTreeMap<u64, Session>,
    notices: Vec<Notice>,
    on_download: Box<dyn Fn(u64, u8) + Send>,
    left_server_after: Duration,
}

impl<A: Api> Updater<A> {
    /// `on_download` receives the workshop id and the percentage while a build is downloaded.
    pub fn new(api: A, library: PathBuf, on_download: impl Fn(u64, u8) + Send + 'static) -> Self {
        Self {
            api,
            library,
            packs: Vec::new(),
            pack_list_due: Instant::now(),
            is_signed_out: false,
            sessions: BTreeMap::new(),
            notices: Vec::new(),
            on_download: Box::new(on_download),
            left_server_after: LEFT_SERVER_AFTER,
        }
    }

    /// The site no longer accepts this PC's key.
    pub fn is_signed_out(&self) -> bool {
        self.is_signed_out
    }

    pub fn take_notices(&mut self) -> Vec<Notice> {
        mem::take(&mut self.notices)
    }

    /// Looks at every pack the player has a build in and takes the next step for each.
    pub fn tick(&mut self, settings: &Settings) -> Vec<PackStatus> {
        self.refresh_pack_list();
        let listed_ids = self.packs.iter().flat_map(|pack| pack.workshop_ids.iter().copied());
        let workshop_ids: BTreeSet<u64> = listed_ids.chain(PackRecord::known_ids()).collect();

        let mut statuses = Vec::new();
        for workshop_id in workshop_ids {
            if let Some(state) = self.check_pack(workshop_id, settings.update_mode(workshop_id)) {
                statuses.push(PackStatus { workshop_id, name: self.pack_name(workshop_id), state });
            }
        }
        add_ids_to_shared_names(&mut statuses);
        statuses
    }

    /// Asks the site about this pack at the next tick and installs what is new, whatever the update mode is.
    pub fn update_now(&mut self, workshop_id: u64) {
        self.pack_list_due = Instant::now();
        let session = self.session(workshop_id);
        session.requested = true;
        session.state = PackState::Checking;
        session.answer = None;
        session.pause = None;
        session.failures = 0;
    }

    fn refresh_pack_list(&mut self) {
        if self.pack_list_due > Instant::now() {
            return;
        }
        let result = self.api.packs();
        let interval = if result.is_ok() { PACK_LIST_INTERVAL } else { RETRY_DELAY };
        self.pack_list_due = Instant::now() + interval;
        match result {
            Ok(packs) => {
                self.packs = packs;
                self.is_signed_out = false;
            }
            Err(error) if is_signed_out(&error) => {
                if !mem::replace(&mut self.is_signed_out, true) {
                    self.notices.push(Notice::SignedOut);
                }
            }
            Err(_) => {}
        }
    }

    fn pack(&self, workshop_id: u64) -> Option<&Pack> {
        self.packs.iter().find(|pack| pack.workshop_ids.contains(&workshop_id))
    }

    fn pack_name(&self, workshop_id: u64) -> String {
        let listed = self.pack(workshop_id).map(|pack| pack.name.clone());
        listed.or_else(|| PackRecord::load(workshop_id).name).unwrap_or_else(|| format!("Pack {workshop_id}"))
    }

    fn folder(&self, workshop_id: u64) -> PackFolder {
        PackFolder::new(steam::pack_folder(&self.library, workshop_id), workshop_id)
    }

    fn session(&mut self, workshop_id: u64) -> &mut Session {
        self.sessions.entry(workshop_id).or_default()
    }

    fn situation(&self, workshop_id: u64, file: Option<FileStamp>) -> Situation {
        Situation {
            site_release: self.pack(workshop_id).map(|pack| pack.updated_at.clone()),
            steam_release: steam::installed_release(&self.library, workshop_id),
            file,
        }
    }

    /// None if the player has no build in this pack.
    fn check_pack(&mut self, workshop_id: u64, mode: UpdateMode) -> Option<PackState> {
        let folder = self.folder(workshop_id);
        let result = if folder.exists() { self.advance(workshop_id, &folder, mode) } else { Ok(None) };
        let state = result.unwrap_or_else(|error| Some(failure_state(&error)));
        match &state {
            Some(state) => self.session(workshop_id).state = state.clone(),
            None => drop(self.sessions.remove(&workshop_id)),
        }
        state
    }

    fn advance(
        &mut self,
        workshop_id: u64,
        folder: &PackFolder,
        mode: UpdateMode,
    ) -> Result<Option<PackState>> {
        if self.session(workshop_id).unpacked.is_none() {
            folder.recover()?;
        }
        let contents = folder.inspect()?;
        let mut record = PackRecord::load(workshop_id);
        let file = contents.build.as_deref().and_then(FileStamp::of);
        if let Some(build) = contents.build.as_deref().filter(|_| file.is_some() && file != record.file) {
            // The player put this build here, so nothing known about the last one counts any more.
            let recipe = vpk::read_recipe(build)?;
            record = PackRecord { name: record.name, recipe, file, ..Default::default() };
            record.save(workshop_id)?;
            let requested = self.session(workshop_id).requested;
            self.sessions.insert(workshop_id, Session { requested, ..Default::default() });
        }
        record.file = file;

        let requested = self.session(workshop_id).requested;
        let may_install = mode == UpdateMode::Automatic || requested;
        if let Some(pending) = record.pending.clone().filter(|build| may_install || build.requested) {
            let follow = |updater: &mut Self| updater.follow_build(workshop_id, folder, record, pending);
            return self.with_retries(workshop_id, follow).map(Some);
        }
        let is_missing = contents.build.is_none();
        if record.recipe.is_none() || (is_missing && !contents.has_official_pack) {
            return Ok(None);
        }
        if mode == UpdateMode::Off && !requested {
            return Ok(Some(PackState::Off));
        }

        // Steam may still be writing, so its files only count once two looks in a row saw the same.
        let snapshot = folder.snapshot();
        let session = self.session(workshop_id);
        let is_settled = mem::replace(&mut session.snapshot, snapshot.clone()) == snapshot;
        if (is_missing || !contents.leftovers.is_empty()) && !is_settled {
            return Ok(Some(session.state.clone()));
        }

        let situation = self.situation(workshop_id, file);
        if !requested {
            if !is_missing && is_on_newest_release(&record, &situation) {
                return self.remove_leftovers(workshop_id, folder, &contents).map(Some);
            }
            if let Some((answered, state)) = &self.session(workshop_id).answer {
                let may_go_ahead = *state == PackState::UpdateReady && mode == UpdateMode::Automatic;
                if *answered == situation && !may_go_ahead {
                    return Ok(Some(state.clone()));
                }
            }
        }
        let check_only = mode == UpdateMode::Ask && !requested;
        let ask = |updater: &mut Self| {
            updater.request_update(
                workshop_id,
                folder,
                record,
                &contents,
                situation.steam_release,
                check_only,
            )
        };
        self.with_retries(workshop_id, ask).map(Some)
    }

    /// Runs a step that needs the site, waiting longer after each failure in a row.
    fn with_retries(
        &mut self,
        workshop_id: u64,
        step: impl FnOnce(&mut Self) -> Result<PackState>,
    ) -> Result<PackState> {
        if let Some(pause) = &self.session(workshop_id).pause {
            if pause.until > Instant::now() {
                return Ok(pause.state.clone());
            }
        }
        let result = step(self);
        let session = self.session(workshop_id);
        session.pause = match &result {
            Ok(PackState::WaitingForSite) => {
                Some(Pause { until: Instant::now() + RETRY_DELAY, state: PackState::WaitingForSite })
            }
            Err(error) if is_waiting_for_turn(error) => {
                Some(Pause { until: Instant::now() + RETRY_DELAY, state: PackState::WaitingForTurn })
            }
            Err(error) if !error.is::<PackInUse>() => {
                session.failures += 1;
                Some(Pause {
                    until: Instant::now() + retry_delay(session.failures),
                    state: failure_state(error),
                })
            }
            _ => None,
        };
        result
    }

    fn request_update(
        &mut self,
        workshop_id: u64,
        folder: &PackFolder,
        mut record: PackRecord,
        contents: &Contents,
        steam_release: Option<u64>,
        check_only: bool,
    ) -> Result<PackState> {
        let missing = contents.build.is_none();
        let request = UpdateRequest {
            missing,
            check_only,
            steam_release,
            ..self.describe_build(workshop_id, &record, contents)?
        };
        let response = self.send(&request)?;
        if response.status == UpdateStatus::Waiting {
            return Ok(PackState::WaitingForSite);
        }

        let requested = mem::take(&mut self.session(workshop_id).requested);
        match response.status {
            UpdateStatus::Queued => {
                record.name = Some(response.pack.name.clone());
                record.pending = Some(pending_build(response, steam_release, requested)?);
                record.save(workshop_id)?;
                Ok(PackState::Building(0))
            }
            UpdateStatus::Current if !missing => {
                record.site_release = Some(response.pack.updated_at);
                record.name = Some(response.pack.name);
                record.steam_release = steam_release;
                record.save(workshop_id)?;
                self.session(workshop_id).failures = 0;
                self.remove_leftovers(workshop_id, folder, contents)
            }
            UpdateStatus::Outdated => {
                let name = self.pack_name(workshop_id);
                self.notices.push(Notice::UpdateReady { workshop_id, name });
                Ok(self.remember_answer(workshop_id, record.file, PackState::UpdateReady))
            }
            _ => {
                let detail = response.detail.unwrap_or_else(|| "The site cannot update this build.".into());
                Ok(self.leave_to_player(workshop_id, record.file, detail))
            }
        }
    }

    /// Removes what Steam left next to a build that is up to date.
    fn remove_leftovers(
        &mut self,
        workshop_id: u64,
        folder: &PackFolder,
        contents: &Contents,
    ) -> Result<PackState> {
        if !contents.leftovers.is_empty() {
            if !self.has_left_server(workshop_id, folder)? {
                return Ok(PackState::Installing);
            }
            pack_folder::remove_files(&contents.leftovers)?;
        }
        Ok(PackState::Current)
    }

    /// True once the game has left the pack alone for long enough. An error while it is in use.
    fn has_left_server(&mut self, workshop_id: u64, folder: &PackFolder) -> Result<bool> {
        let result = folder.ensure_not_in_use();
        let left_server_after = self.left_server_after;
        let free_since = &mut self.session(workshop_id).free_since;
        if result.is_err() {
            *free_since = None;
        }
        result?;
        let has_left = free_since.get_or_insert_with(Instant::now).elapsed() >= left_server_after;
        if has_left {
            *free_since = None;
        }
        Ok(has_left)
    }

    fn leave_to_player(&mut self, workshop_id: u64, file: Option<FileStamp>, detail: String) -> PackState {
        let name = self.pack_name(workshop_id);
        self.notices.push(Notice::NeedsSite { name, detail });
        self.remember_answer(workshop_id, file, PackState::NeedsSite)
    }

    fn remember_answer(&mut self, workshop_id: u64, file: Option<FileStamp>, state: PackState) -> PackState {
        let situation = self.situation(workshop_id, file);
        let session = self.session(workshop_id);
        session.answer = Some((situation, state.clone()));
        session.failures = 0;
        state
    }

    /// The site knows a build by its job, else by its checksum, else by the recipe in it.
    fn describe_build(
        &mut self,
        workshop_id: u64,
        record: &PackRecord,
        contents: &Contents,
    ) -> Result<UpdateRequest> {
        let mut sha256 = None;
        if let (None, Some(build), Some(stamp)) = (&record.job_id, &contents.build, record.file) {
            // The site has checksums of single files only, not of sets.
            if !pack_folder::is_index(build) {
                let known = self.session(workshop_id).sha256.take().filter(|(file, _)| *file == stamp);
                let checksum =
                    known.map_or_else(|| api::sha256_of_file(build), |(_, checksum)| Ok(checksum))?;
                self.session(workshop_id).sha256 = Some((stamp, checksum.clone()));
                sha256 = Some(checksum);
            }
        }
        Ok(UpdateRequest {
            workshop_id,
            job_id: record.job_id.clone(),
            sha256,
            recipe: record.recipe.clone(),
            ..Default::default()
        })
    }

    fn send(&mut self, request: &UpdateRequest) -> Result<UpdateResponse> {
        let response = self.api.request_update(request)?;
        // The answer can be newer than the pack list.
        if let Some(pack) = self.packs.iter_mut().find(|pack| pack.pack_id == response.pack.pack_id) {
            pack.updated_at.clone_from(&response.pack.updated_at);
        }
        Ok(response)
    }

    fn follow_build(
        &mut self,
        workshop_id: u64,
        folder: &PackFolder,
        mut record: PackRecord,
        pending: PendingBuild,
    ) -> Result<PackState> {
        if self.pack(workshop_id).is_some_and(|pack| pack.updated_at != pending.site_release) {
            return self.drop_outdated_build(workshop_id, record, &pending);
        }
        if self.session(workshop_id).unpacked.is_none() {
            let build = match self.api.build(&pending.job_id) {
                Err(error) => return Err(self.forget_expired_build(workshop_id, record, &pending, error)),
                Ok(build) => build,
            };
            match build.status {
                BuildStatus::Completed => {}
                BuildStatus::InProgress => {
                    return Ok(PackState::Building(build.progress.clamp(0.0, 100.0) as u8));
                }
                BuildStatus::Failed | BuildStatus::Cancelled => {
                    record.pending = None;
                    record.save(workshop_id)?;
                    let detail = build.error.unwrap_or_else(|| "The build was cancelled.".into());
                    return Ok(self.leave_to_player(workshop_id, record.file, detail));
                }
            }
            let path = folder.download_path()?;
            let on_progress = |percent| (self.on_download)(workshop_id, percent);
            let sha256 = match self.api.download(&pending.job_id, &path, &on_progress) {
                Err(error) => return Err(self.forget_expired_build(workshop_id, record, &pending, error)),
                Ok(sha256) => sha256,
            };
            let is_intact = build.sha256.is_none_or(|expected| expected.eq_ignore_ascii_case(&sha256));
            ensure!(is_intact, pack_folder::DAMAGED);
            self.session(workshop_id).unpacked = Some(folder.unpack(&path)?);
        }
        self.install(workshop_id, folder, pending)
    }

    /// A newer release came out before this build went in, so the next step asks for one on that.
    fn drop_outdated_build(
        &mut self,
        workshop_id: u64,
        mut record: PackRecord,
        pending: &PendingBuild,
    ) -> Result<PackState> {
        record.pending = None;
        record.save(workshop_id)?;
        let session = self.session(workshop_id);
        session.requested |= pending.requested;
        session.unpacked = None;
        Ok(PackState::Checking)
    }

    /// Drops a build the site no longer has, so the next step asks for a new one.
    fn forget_expired_build(
        &mut self,
        workshop_id: u64,
        mut record: PackRecord,
        pending: &PendingBuild,
        error: anyhow::Error,
    ) -> anyhow::Error {
        if !matches!(error.downcast_ref(), Some(ApiError::BuildNotFound)) {
            return error;
        }
        self.session(workshop_id).requested |= pending.requested;
        record.pending = None;
        record.save(workshop_id).err().unwrap_or(error)
    }

    fn install(&mut self, workshop_id: u64, folder: &PackFolder, pending: PendingBuild) -> Result<PackState> {
        let files = self.session(workshop_id).unpacked.clone().unwrap_or_default();
        let result = match self.has_left_server(workshop_id, folder) {
            Ok(true) => folder.install(&files),
            Ok(false) => return Ok(PackState::Installing),
            Err(error) => Err(error),
        };
        match result {
            Err(error) if error.is::<PackInUse>() => return Ok(PackState::Ready),
            Err(error) => {
                self.session(workshop_id).unpacked = None;
                return Err(error);
            }
            Ok(()) => {}
        }
        self.sessions.remove(&workshop_id);

        let build = folder.inspect()?.build.context("The new build is not in its folder.")?;
        let name = self.pack_name(workshop_id);
        PackRecord {
            name: Some(name.clone()),
            job_id: Some(pending.job_id),
            recipe: vpk::read_recipe(&build)?,
            file: FileStamp::of(&build),
            site_release: Some(pending.site_release),
            steam_release: pending.steam_release,
            pending: None,
        }
        .save(workshop_id)?;
        self.notices.push(Notice::Updated { name, skipped: pending.skipped });
        Ok(PackState::Current)
    }
}

fn pending_build(
    response: UpdateResponse,
    steam_release: Option<u64>,
    requested: bool,
) -> Result<PendingBuild> {
    Ok(PendingBuild {
        job_id: response.job_id.context("The site's answer could not be read.")?,
        site_release: response.pack.updated_at,
        steam_release,
        skipped: response.skipped,
        requested,
    })
}

fn is_on_newest_release(record: &PackRecord, situation: &Situation) -> bool {
    let matches_site = situation.site_release.is_none() || situation.site_release == record.site_release;
    record.site_release.is_some() && matches_site && situation.steam_release <= record.steam_release
}

fn is_signed_out(error: &anyhow::Error) -> bool {
    matches!(error.downcast_ref(), Some(ApiError::SignedOut))
}

fn is_waiting_for_turn(error: &anyhow::Error) -> bool {
    matches!(error.downcast_ref(), Some(ApiError::TooManyBuilds))
}

fn failure_state(error: &anyhow::Error) -> PackState {
    if error.is::<PackInUse>() {
        PackState::InUse
    } else if is_signed_out(error) {
        PackState::SignedOut
    } else if is_waiting_for_turn(error) {
        PackState::WaitingForTurn
    } else {
        PackState::Failed(error.to_string())
    }
}

fn retry_delay(failures: u32) -> Duration {
    let doublings = failures.saturating_sub(1).min(10);
    (RETRY_DELAY * 2u32.pow(doublings)).min(MAX_RETRY_DELAY)
}

/// GFL is on the workshop twice, so one player can have both.
fn add_ids_to_shared_names(statuses: &mut [PackStatus]) {
    let names: Vec<String> = statuses.iter().map(|status| status.name.clone()).collect();
    for status in statuses {
        if names.iter().filter(|name| **name == status.name).count() > 1 {
            status.name = format!("{} ({})", status.name, status.workshop_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::fs;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::OnceLock;

    use super::*;
    use crate::api::Build;
    use crate::pack_folder::fixture::{file_names, open_like_cs2, write_build, write_official_set};
    use crate::steam::fixture::{write_workshop_record, WORKSHOP_ID};

    /// The records folder is shared by the whole test run, so every test uses its own workshop id.
    fn unused_workshop_id() -> u64 {
        static CONFIG_FOLDER: OnceLock<tempfile::TempDir> = OnceLock::new();
        static NEXT_ID: AtomicU64 = AtomicU64::new(WORKSHOP_ID);
        CONFIG_FOLDER.get_or_init(|| {
            let folder = tempfile::tempdir().unwrap();
            std::env::set_var("VPKEDITOR_CONFIG_DIR", folder.path());
            folder
        });
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    }

    /// Acts like the site: one release at a time, and builds that are ready at the second look.
    struct FakeSite {
        workshop_id: u64,
        release: RefCell<String>,
        steam_release: Cell<u64>,
        looks_at_build: RefCell<BTreeMap<String, u32>>,
        requests: RefCell<Vec<UpdateRequest>>,
        downloads: Cell<u32>,
        refuses: Cell<bool>,
        is_offline: Cell<bool>,
        sends_damaged_files: Cell<bool>,
        lost_the_file: Cell<bool>,
        fails_builds: Cell<bool>,
        has_too_many_builds: Cell<bool>,
    }

    impl FakeSite {
        fn pack(&self, workshop_id: u64) -> Pack {
            Pack {
                pack_id: format!("p{workshop_id}"),
                name: format!("Server {workshop_id}"),
                workshop_ids: vec![workshop_id],
                updated_at: self.release.borrow().clone(),
            }
        }
    }

    impl Api for FakeSite {
        fn packs(&self) -> Result<Vec<Pack>> {
            ensure!(!self.is_offline.get(), "offline");
            Ok(vec![self.pack(self.workshop_id), self.pack(other_pack(self.workshop_id))])
        }

        fn request_update(&self, request: &UpdateRequest) -> Result<UpdateResponse> {
            ensure!(!self.is_offline.get(), "offline");
            ensure!(!self.has_too_many_builds.get(), ApiError::TooManyBuilds);
            self.requests.borrow_mut().push(request.clone());
            let job_id = format!("job {}", request.workshop_id);
            self.looks_at_build.borrow_mut().insert(job_id.clone(), 0);
            let built_on = request.recipe.as_ref().and_then(|recipe| recipe["version"].as_str());
            let is_current = built_on == Some(self.release.borrow().as_str());
            let status = if request.steam_release > Some(self.steam_release.get()) {
                UpdateStatus::Waiting
            } else if !request.missing && is_current {
                UpdateStatus::Current
            } else if self.refuses.get() {
                UpdateStatus::NeedsEditor
            } else if request.check_only {
                UpdateStatus::Outdated
            } else {
                UpdateStatus::Queued
            };
            Ok(UpdateResponse {
                status,
                detail: Some("Reason.".into()),
                job_id: Some(job_id),
                skipped: vec!["Skipped pick".into()],
                pack: self.pack(request.workshop_id),
            })
        }

        fn build(&self, job_id: &str) -> Result<Build> {
            let mut looks = self.looks_at_build.borrow_mut();
            let looks = looks.get_mut(job_id).unwrap();
            *looks += 1;
            let status = match *looks {
                1 => BuildStatus::InProgress,
                _ if self.fails_builds.get() => BuildStatus::Failed,
                _ => BuildStatus::Completed,
            };
            Ok(Build {
                status,
                progress: 40.0,
                error: None,
                sha256: self.sends_damaged_files.get().then(|| "0".repeat(64)),
            })
        }

        fn download(&self, _: &str, to: &Path, _: &dyn Fn(u8)) -> Result<String> {
            self.downloads.set(self.downloads.get() + 1);
            ensure!(!self.lost_the_file.get(), ApiError::BuildNotFound);
            write_build(to, &self.release.borrow());
            api::sha256_of_file(to)
        }
    }

    /// Far enough away that no test gets this id as its own.
    fn other_pack(workshop_id: u64) -> u64 {
        const DISTANCE: u64 = 1_000_000;
        workshop_id + DISTANCE
    }

    struct TestPc {
        temp: tempfile::TempDir,
        workshop_id: u64,
        updater: Updater<FakeSite>,
        settings: Settings,
    }

    impl TestPc {
        /// A player with a build on release r1, in a folder Steam has not touched since.
        fn new(mode: UpdateMode) -> Self {
            let temp = tempfile::tempdir().unwrap();
            let workshop_id = unused_workshop_id();
            let site = FakeSite {
                workshop_id,
                release: RefCell::new("r1".into()),
                steam_release: Cell::new(1),
                looks_at_build: RefCell::default(),
                requests: RefCell::default(),
                downloads: Cell::default(),
                refuses: Cell::default(),
                is_offline: Cell::default(),
                sends_damaged_files: Cell::default(),
                lost_the_file: Cell::default(),
                fails_builds: Cell::default(),
                has_too_many_builds: Cell::default(),
            };
            let mut updater = Updater::new(site, temp.path().into(), |_, _| {});
            updater.left_server_after = Duration::ZERO;
            let settings = Settings { packs: BTreeMap::from([(workshop_id, mode)]) };
            let pc = Self { temp, workshop_id, updater, settings };
            pc.install_first_build(workshop_id);
            pc
        }

        /// Adds a build in the server's other pack.
        fn with_other_pack(mut self, mode: UpdateMode) -> (Self, u64) {
            let other_id = other_pack(self.workshop_id);
            self.settings.packs.insert(other_id, mode);
            self.install_first_build(other_id);
            (self, other_id)
        }

        fn install_first_build(&self, workshop_id: u64) {
            fs::create_dir_all(self.folder_of(workshop_id)).unwrap();
            write_build(&self.build_path_of(workshop_id), "r1");
            self.set_steam_release(1);
        }

        fn folder_of(&self, workshop_id: u64) -> PathBuf {
            steam::pack_folder(self.temp.path(), workshop_id)
        }

        fn folder(&self) -> PathBuf {
            self.folder_of(self.workshop_id)
        }

        fn build_path_of(&self, workshop_id: u64) -> PathBuf {
            self.folder_of(workshop_id).join(vpk::single_name(workshop_id))
        }

        fn build_path(&self) -> PathBuf {
            self.build_path_of(self.workshop_id)
        }

        fn set_steam_release(&self, release: u64) {
            let releases = self.settings.packs.keys().map(|&workshop_id| (workshop_id, release)).collect();
            write_workshop_record(self.temp.path(), &releases);
        }

        fn steam_downloads(&self, release: u64) {
            for &workshop_id in self.settings.packs.keys() {
                write_official_set(&self.folder_of(workshop_id), workshop_id);
            }
            self.set_steam_release(release);
        }

        fn site_publishes(&mut self, release: &str, steam_release: u64) {
            *self.site().release.borrow_mut() = release.into();
            self.site().steam_release.set(steam_release);
            self.updater.pack_list_due = Instant::now();
            self.skip_pauses();
        }

        fn skip_pauses(&mut self) {
            self.updater.sessions.values_mut().for_each(|session| session.pause = None);
        }

        fn site(&self) -> &FakeSite {
            &self.updater.api
        }

        fn tick_all(&mut self) -> Vec<(u64, PackState)> {
            let statuses = self.updater.tick(&self.settings);
            statuses.into_iter().map(|status| (status.workshop_id, status.state)).collect()
        }

        fn tick(&mut self) -> Option<PackState> {
            let states = self.tick_all();
            states
                .into_iter()
                .find(|(workshop_id, _)| *workshop_id == self.workshop_id)
                .map(|(_, state)| state)
        }

        /// Looks until nothing is moving any more.
        fn settle_all(&mut self) -> Vec<(u64, PackState)> {
            (0..8).map(|_| self.tick_all()).last().unwrap()
        }

        fn settle(&mut self) -> Option<PackState> {
            (0..8).map(|_| self.tick()).last().unwrap()
        }

        fn version_of(&self, workshop_id: u64) -> String {
            let recipe = vpk::read_recipe(&self.build_path_of(workshop_id)).unwrap().unwrap();
            recipe["version"].as_str().unwrap().to_string()
        }

        fn installed_version(&self) -> String {
            self.version_of(self.workshop_id)
        }

        fn assert_only_the_build_is_left(&self) {
            assert_eq!(file_names(&self.folder()), [vpk::single_name(self.workshop_id)]);
        }

        fn request_count(&self) -> usize {
            self.site().requests.borrow().len()
        }
    }

    #[test]
    fn automatic_updates_the_build_and_removes_steams_files() {
        let mut pc = TestPc::new(UpdateMode::Automatic);
        assert_eq!(pc.settle(), Some(PackState::Current));
        assert_eq!(pc.request_count(), 1, "a current build is asked about once");

        pc.steam_downloads(2);
        assert_eq!(pc.settle(), Some(PackState::WaitingForSite), "Steam can be faster than the site");
        assert!(file_names(&pc.folder()).len() > 1, "until then the official pack has to work");

        pc.site_publishes("r2", 2);
        assert_eq!(pc.settle(), Some(PackState::Current));
        assert_eq!(pc.installed_version(), "r2");
        pc.assert_only_the_build_is_left();
        let name = format!("Server {}", pc.workshop_id);
        let skipped = vec!["Skipped pick".into()];
        assert_eq!(pc.updater.take_notices(), [Notice::Updated { name, skipped }]);
    }

    #[test]
    fn the_same_release_from_steam_is_removed_without_the_site() {
        let mut pc = TestPc::new(UpdateMode::Ask);
        pc.settle();
        pc.site().is_offline.set(true);
        pc.steam_downloads(1);
        pc.tick();
        assert!(file_names(&pc.folder()).len() > 1, "Steam may still be writing");
        assert_eq!(pc.tick(), Some(PackState::Current));
        pc.updater.packs.clear();
        assert_eq!(pc.updater.pack_name(pc.workshop_id), pc.site().pack(pc.workshop_id).name);
        pc.assert_only_the_build_is_left();
        assert_eq!(pc.request_count(), 1);
    }

    #[test]
    fn ask_installs_nothing_until_the_player_says_so() {
        let mut pc = TestPc::new(UpdateMode::Ask);
        pc.settle();
        pc.site_publishes("r2", 2);
        pc.steam_downloads(2);
        assert_eq!(pc.settle(), Some(PackState::UpdateReady));
        assert_eq!(pc.installed_version(), "r1");
        assert_eq!(pc.request_count(), 2, "one question per release");
        assert_eq!(pc.updater.take_notices().len(), 1);
        assert!(pc.site().requests.borrow().last().unwrap().check_only);

        pc.updater.update_now(pc.workshop_id);
        assert_eq!(pc.settle(), Some(PackState::Current));
        assert_eq!(pc.installed_version(), "r2");
        pc.assert_only_the_build_is_left();
    }

    #[test]
    fn update_now_counts_once() {
        let mut pc = TestPc::new(UpdateMode::Ask);
        pc.settle();
        pc.updater.update_now(pc.workshop_id);
        assert_eq!(pc.settle(), Some(PackState::Current));
        assert_eq!(pc.request_count(), 2, "it asks the site even if nothing seems new");

        pc.site_publishes("r2", 1);
        assert_eq!(pc.settle(), Some(PackState::UpdateReady));
        assert_eq!(pc.installed_version(), "r1");
    }

    #[test]
    fn update_now_works_when_updates_are_off() {
        let mut pc = TestPc::new(UpdateMode::Off);
        pc.site_publishes("r2", 1);
        assert_eq!(pc.settle(), Some(PackState::Off));
        pc.updater.update_now(pc.workshop_id);
        assert_eq!(pc.settle(), Some(PackState::Off));
        assert_eq!(pc.installed_version(), "r2");
    }

    #[test]
    fn off_changes_nothing() {
        let mut pc = TestPc::new(UpdateMode::Off);
        pc.site_publishes("r2", 2);
        pc.steam_downloads(2);
        let names = file_names(&pc.folder());
        assert_eq!(pc.settle(), Some(PackState::Off));
        assert_eq!(file_names(&pc.folder()), names);
        assert_eq!(pc.request_count(), 0);
    }

    #[test]
    fn a_build_steam_deleted_comes_back() {
        let mut pc = TestPc::new(UpdateMode::Automatic);
        pc.settle();
        fs::remove_file(pc.build_path()).unwrap();
        assert_eq!(pc.settle(), None, "an empty folder means Steam is at work or the pack was removed");
        pc.steam_downloads(1);
        assert_eq!(pc.settle(), Some(PackState::Current));
        assert!(pc.site().requests.borrow().last().unwrap().missing);
        assert_eq!(pc.installed_version(), "r1");
        pc.assert_only_the_build_is_left();
    }

    #[test]
    fn a_deleted_build_is_reported_once_per_answer() {
        let mut pc = TestPc::new(UpdateMode::Ask);
        pc.settle();
        fs::remove_file(pc.build_path()).unwrap();
        pc.steam_downloads(1);
        assert_eq!(pc.settle(), Some(PackState::UpdateReady));
        assert_eq!((pc.updater.take_notices().len(), pc.request_count()), (1, 2));

        pc.site().fails_builds.set(true);
        pc.updater.update_now(pc.workshop_id);
        assert_eq!(pc.settle(), Some(PackState::NeedsSite));
        assert_eq!((pc.updater.take_notices().len(), pc.request_count()), (1, 3));
    }

    #[test]
    fn a_refused_update_leaves_the_folder_alone_and_is_reported_once() {
        let mut pc = TestPc::new(UpdateMode::Automatic);
        pc.settle();
        pc.site().refuses.set(true);
        pc.site_publishes("r2", 2);
        pc.steam_downloads(2);
        let names = file_names(&pc.folder());
        assert_eq!(pc.settle(), Some(PackState::NeedsSite));
        assert_eq!(file_names(&pc.folder()), names);
        assert_eq!((pc.updater.take_notices().len(), pc.request_count()), (1, 2));

        // The player builds it on the site and puts the file in place.
        pc.site().refuses.set(false);
        fs::remove_file(pc.build_path()).unwrap();
        write_build(&pc.build_path(), "r2, made by hand");
        *pc.site().release.borrow_mut() = "r2, made by hand".into();
        assert_eq!(pc.settle(), Some(PackState::Current));
        pc.assert_only_the_build_is_left();
    }

    #[test]
    fn a_build_is_downloaded_during_a_game_and_goes_in_after_it() {
        let mut pc = TestPc::new(UpdateMode::Automatic);
        pc.settle();
        pc.site_publishes("r2", 1);
        let in_use = open_like_cs2(&pc.build_path());
        assert_eq!(pc.settle(), Some(PackState::Ready));
        assert_eq!((pc.installed_version().as_str(), pc.site().downloads.get()), ("r1", 1));
        assert!(pc.updater.take_notices().is_empty());

        pc.site().is_offline.set(true);
        drop(in_use);
        assert_eq!(pc.tick(), Some(PackState::Current), "the swap needs nothing from the site");
        assert_eq!((pc.installed_version().as_str(), pc.site().downloads.get()), ("r2", 1));
        pc.assert_only_the_build_is_left();
    }

    #[test]
    fn a_map_change_is_not_mistaken_for_leaving() {
        let mut pc = TestPc::new(UpdateMode::Automatic);
        pc.settle();
        pc.updater.left_server_after = LEFT_SERVER_AFTER;
        pc.site_publishes("r2", 1);
        let first_map = open_like_cs2(&pc.build_path());
        assert_eq!(pc.settle(), Some(PackState::Ready));
        drop(first_map);
        assert_eq!(pc.settle(), Some(PackState::Installing));
        assert_eq!(pc.installed_version(), "r1");

        let next_map = open_like_cs2(&pc.build_path());
        assert_eq!(pc.settle(), Some(PackState::Ready));
        assert_eq!(pc.updater.session(pc.workshop_id).free_since, None, "the wait starts over");
        drop(next_map);
        pc.settle();
        pc.updater.left_server_after = Duration::ZERO;
        assert_eq!(pc.settle(), Some(PackState::Current));
        assert_eq!((pc.installed_version().as_str(), pc.site().downloads.get()), ("r2", 1));
    }

    #[test]
    fn steams_files_stay_while_the_game_uses_them() {
        let mut pc = TestPc::new(UpdateMode::Automatic);
        pc.settle();
        pc.steam_downloads(1);
        let names = file_names(&pc.folder());
        let in_use = open_like_cs2(&pc.folder().join(vpk::index_name(pc.workshop_id)));
        assert_eq!(pc.settle(), Some(PackState::InUse));
        assert_eq!(file_names(&pc.folder()), names);
        drop(in_use);
        assert_eq!(pc.settle(), Some(PackState::Current));
        assert_eq!(pc.updater.session(pc.workshop_id).free_since, None, "the next update waits again");
        pc.assert_only_the_build_is_left();
    }

    #[test]
    fn a_release_during_the_game_replaces_the_waiting_build() {
        let mut pc = TestPc::new(UpdateMode::Automatic);
        pc.settle();
        pc.site_publishes("r2", 1);
        let in_use = open_like_cs2(&pc.build_path());
        assert_eq!(pc.settle(), Some(PackState::Ready));
        pc.site_publishes("r3", 1);
        assert_eq!(pc.settle(), Some(PackState::Ready));
        drop(in_use);
        assert_eq!(pc.settle(), Some(PackState::Current));
        assert_eq!((pc.installed_version().as_str(), pc.site().downloads.get()), ("r3", 2));
        assert_eq!(pc.updater.take_notices().len(), 1, "the player hears of one update");
        pc.assert_only_the_build_is_left();
    }

    #[test]
    fn nothing_is_downloaded_during_a_game_without_the_players_word() {
        let mut pc = TestPc::new(UpdateMode::Ask);
        pc.settle();
        pc.site_publishes("r2", 1);
        let _in_use = open_like_cs2(&pc.build_path());
        assert_eq!(pc.settle(), Some(PackState::UpdateReady));
        assert_eq!(pc.site().downloads.get(), 0);
        pc.updater.update_now(pc.workshop_id);
        assert_eq!(pc.settle(), Some(PackState::Ready));
        assert_eq!((pc.installed_version().as_str(), pc.site().downloads.get()), ("r1", 1));
    }

    #[test]
    fn a_waiting_build_needs_the_players_word_once_they_want_to_be_asked() {
        let mut pc = TestPc::new(UpdateMode::Automatic);
        pc.settle();
        let game = open_like_cs2(&pc.build_path());
        pc.site_publishes("r2", 1);
        assert_eq!(pc.settle(), Some(PackState::Ready));

        pc.settings.packs.insert(pc.workshop_id, UpdateMode::Ask);
        drop(game);
        assert_eq!(pc.settle(), Some(PackState::UpdateReady));
        assert_eq!(pc.installed_version(), "r1");

        pc.updater.update_now(pc.workshop_id);
        assert_eq!(pc.settle(), Some(PackState::Current));
        assert_eq!(pc.installed_version(), "r2");
        assert_eq!(pc.site().downloads.get(), 1, "the waiting build is used");
    }

    #[test]
    fn a_damaged_download_is_not_installed_or_fetched_again_at_once() {
        let mut pc = TestPc::new(UpdateMode::Automatic);
        pc.settle();
        pc.site().sends_damaged_files.set(true);
        pc.site_publishes("r2", 1);
        assert_eq!(pc.settle(), Some(PackState::Failed(pack_folder::DAMAGED.into())));
        assert_eq!((pc.installed_version().as_str(), pc.site().downloads.get()), ("r1", 1));

        pc.site().sends_damaged_files.set(false);
        pc.skip_pauses();
        assert_eq!(pc.settle(), Some(PackState::Current));
        assert_eq!(pc.installed_version(), "r2");
        pc.assert_only_the_build_is_left();
    }

    #[test]
    fn a_build_the_site_deleted_is_asked_for_again() {
        let mut pc = TestPc::new(UpdateMode::Ask);
        pc.settle();
        pc.site_publishes("r2", 1);
        pc.site().lost_the_file.set(true);
        pc.updater.update_now(pc.workshop_id);
        assert!(matches!(pc.settle(), Some(PackState::Failed(_))));
        assert_eq!(pc.site().downloads.get(), 1);

        pc.site().lost_the_file.set(false);
        pc.skip_pauses();
        assert_eq!(pc.settle(), Some(PackState::Current));
        assert_eq!((pc.installed_version().as_str(), pc.request_count()), ("r2", 3));
    }

    #[test]
    fn a_restarted_app_continues_with_the_build_it_waited_for() {
        let mut pc = TestPc::new(UpdateMode::Automatic);
        pc.settle();
        pc.site_publishes("r2", 1);
        assert_eq!(pc.tick(), Some(PackState::Building(0)));
        pc.updater.sessions.clear();
        assert_eq!(pc.settle(), Some(PackState::Current));
        assert_eq!((pc.installed_version().as_str(), pc.request_count()), ("r2", 2));
    }

    #[test]
    fn two_packs_are_updated_side_by_side() {
        let (mut pc, other_id) = TestPc::new(UpdateMode::Automatic).with_other_pack(UpdateMode::Automatic);
        let first_id = pc.workshop_id;
        let both = |state: PackState| [(first_id, state.clone()), (other_id, state)];
        assert_eq!(pc.settle_all(), both(PackState::Current));

        pc.site_publishes("r2", 2);
        pc.steam_downloads(2);
        pc.tick_all();
        assert_eq!(pc.tick_all(), both(PackState::Building(0)), "neither waits for the other");
        assert_eq!(pc.settle_all(), both(PackState::Current));
        assert_eq!(pc.updater.take_notices().len(), 2);
        for workshop_id in [first_id, other_id] {
            assert_eq!(pc.version_of(workshop_id), "r2");
            assert_eq!(file_names(&pc.folder_of(workshop_id)), [vpk::single_name(workshop_id)]);
        }
    }

    #[test]
    fn each_pack_keeps_its_own_setting() {
        let (mut pc, other_id) = TestPc::new(UpdateMode::Ask).with_other_pack(UpdateMode::Ask);
        let first_id = pc.workshop_id;
        pc.settle_all();
        pc.site_publishes("r2", 1);
        assert_eq!(pc.settle_all(), [(first_id, PackState::UpdateReady), (other_id, PackState::UpdateReady)]);

        pc.updater.update_now(other_id);
        assert_eq!(pc.settle_all(), [(first_id, PackState::UpdateReady), (other_id, PackState::Current)]);
        assert_eq!((pc.version_of(first_id), pc.version_of(other_id)), ("r1".into(), "r2".into()));

        pc.settings.packs.insert(first_id, UpdateMode::Off);
        assert_eq!(pc.settle_all(), [(first_id, PackState::Off), (other_id, PackState::Current)]);
    }

    #[test]
    fn a_pack_in_use_does_not_hold_back_the_other() {
        let (mut pc, other_id) = TestPc::new(UpdateMode::Automatic).with_other_pack(UpdateMode::Automatic);
        let first_id = pc.workshop_id;
        pc.settle_all();
        pc.site_publishes("r2", 1);
        let in_use = open_like_cs2(&pc.build_path());
        assert_eq!(pc.settle_all(), [(first_id, PackState::Ready), (other_id, PackState::Current)]);
        assert_eq!((pc.version_of(first_id), pc.version_of(other_id)), ("r1".into(), "r2".into()));
        drop(in_use);
        assert_eq!(pc.settle_all(), [(first_id, PackState::Current), (other_id, PackState::Current)]);
        assert_eq!(pc.version_of(first_id), "r2");
    }

    #[test]
    fn a_pack_waits_for_its_turn_when_the_site_is_busy() {
        let mut pc = TestPc::new(UpdateMode::Ask);
        pc.settle();
        pc.site_publishes("r2", 1);
        pc.site().has_too_many_builds.set(true);
        pc.updater.update_now(pc.workshop_id);
        assert_eq!(pc.settle(), Some(PackState::WaitingForTurn));
        assert_eq!(pc.updater.session(pc.workshop_id).failures, 0, "waiting is not a failure");

        pc.site().has_too_many_builds.set(false);
        pc.skip_pauses();
        assert_eq!(pc.settle(), Some(PackState::Current), "the player's click still counts");
        assert_eq!(pc.installed_version(), "r2");
    }

    #[test]
    fn waits_longer_after_each_failure() {
        let minutes = [1, 2, 3, 7, 1000].map(|failures| retry_delay(failures).as_secs() / 60);
        assert_eq!(minutes, [1, 2, 4, 60, 60]);
    }
}
