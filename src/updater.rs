//! Decides when to ask the site about a pack, and follows a build until it is installed.

use std::collections::{BTreeMap, BTreeSet};
use std::mem;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};

use crate::api::{self, Api, ApiError, BuildStatus, Pack, UpdateRequest, UpdateResponse, UpdateStatus};
use crate::pack_folder::{self, Contents, FileStamp, PackFolder, PackInUse, Snapshot};
use crate::storage::{PackRecord, PendingBuild, Settings, UpdateMode};
use crate::{steam, vpk};

const PACK_LIST_INTERVAL: Duration = Duration::from_secs(10 * 60);
const RETRY_DELAY: Duration = Duration::from_secs(60);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(60 * 60);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum PackState {
    #[default]
    Checking,
    Current,
    /// There is a new release, and the player wants to be asked.
    UpdateReady,
    /// Steam has a release the site is still fetching.
    WaitingForSite,
    Building(u8),
    Downloading(u8),
    InUse,
    /// Only the player can settle this, on the site.
    NeedsSite,
    Failed(String),
    SignedOut,
    Off,
}

impl PackState {
    /// The next step comes by itself within seconds.
    pub fn is_active(&self) -> bool {
        matches!(self, Self::Checking | Self::Building(_) | Self::Downloading(_))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackStatus {
    pub workshop_id: u64,
    pub name: String,
    pub pack_id: Option<String>,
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
        }
    }

    pub fn packs(&self) -> &[Pack] {
        &self.packs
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
                statuses.push(PackStatus {
                    workshop_id,
                    name: self.pack_name(workshop_id),
                    pack_id: self.pack(workshop_id).map(|pack| pack.pack_id.clone()),
                    state,
                });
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

    /// Builds the changes in one pack on another pack. The first pack stays as it is.
    pub fn copy_changes(&mut self, from_id: u64, to_pack: &str) -> Result<()> {
        let record = PackRecord::load(from_id);
        ensure!(record.recipe.is_some(), "There is no build of yours in this pack.");
        let contents = self.folder(from_id).inspect()?;
        let request = UpdateRequest {
            to_pack: Some(to_pack.to_string()),
            ..self.describe_build(from_id, &record, &contents)?
        };
        let response = self.send(&request)?;
        if response.status != UpdateStatus::Queued {
            bail!(response.detail.unwrap_or_else(|| "The site could not copy these changes.".into()));
        }

        let target = &response.pack;
        let has_folder = |id: &u64| self.folder(*id).exists();
        let installed_id = target.workshop_ids.iter().copied().find(has_folder);
        let Some(to_id) = installed_id.or(target.workshop_id) else {
            bail!("{} is not on the Steam workshop.", target.name);
        };
        let folder = self.folder(to_id);
        folder.create()?;
        let mut record = PackRecord::load(to_id);
        record.file = folder.inspect()?.build.as_deref().and_then(FileStamp::of);
        record.pending = Some(pending_build(response, steam::installed_release(&self.library, to_id), true)?);
        record.save(to_id)?;
        self.sessions.remove(&to_id);
        Ok(())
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
        self.pack(workshop_id).map_or_else(|| format!("Pack {workshop_id}"), |pack| pack.name.clone())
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
            record = PackRecord { recipe: vpk::read_recipe(build)?, file, ..Default::default() };
            record.save(workshop_id)?;
            let requested = self.session(workshop_id).requested;
            self.sessions.insert(workshop_id, Session { requested, ..Default::default() });
        }
        record.file = file;

        let requested = self.session(workshop_id).requested;
        let is_enabled = mode != UpdateMode::Off
            || requested
            || record.pending.as_ref().is_some_and(|build| build.requested);
        if let Some(pending) = record.pending.clone().filter(|_| is_enabled) {
            let follow = |updater: &mut Self| updater.follow_build(workshop_id, folder, record, pending);
            return self.with_retries(workshop_id, follow).map(Some);
        }
        let is_missing = contents.build.is_none();
        if record.recipe.is_none() || (is_missing && !contents.has_official_pack) {
            return Ok(None);
        }
        if !is_enabled {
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
                pack_folder::remove_files(&contents.leftovers)?;
                return Ok(Some(PackState::Current));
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
            updater.request_update(workshop_id, record, &contents, situation.steam_release, check_only)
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
                record.pending = Some(pending_build(response, steam_release, requested)?);
                record.save(workshop_id)?;
                Ok(PackState::Building(0))
            }
            UpdateStatus::Current if !missing => {
                record.site_release = Some(response.pack.updated_at);
                record.steam_release = steam_release;
                record.save(workshop_id)?;
                self.session(workshop_id).failures = 0;
                pack_folder::remove_files(&contents.leftovers)?;
                Ok(PackState::Current)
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
            folder.ensure_not_in_use()?;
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
        if let Err(error) = folder.install(&files) {
            if !error.is::<PackInUse>() {
                self.session(workshop_id).unpacked = None;
            }
            return Err(error);
        }
        self.sessions.remove(&workshop_id);

        let build = folder.inspect()?.build.context("The new build is not in its folder.")?;
        PackRecord {
            job_id: Some(pending.job_id),
            recipe: vpk::read_recipe(&build)?,
            file: FileStamp::of(&build),
            site_release: Some(pending.site_release),
            steam_release: pending.steam_release,
            pending: None,
        }
        .save(workshop_id)?;
        let name = self.pack_name(workshop_id);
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

fn failure_state(error: &anyhow::Error) -> PackState {
    if error.is::<PackInUse>() {
        PackState::InUse
    } else if is_signed_out(error) {
        PackState::SignedOut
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
    use std::fs::{self, File};
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::OnceLock;

    use super::*;
    use crate::api::Build;
    use crate::pack_folder::fixture::{file_names, write_build, write_official_set};

    /// The records folder is shared by the whole test run, so every test uses its own workshop id.
    fn unused_workshop_id() -> u64 {
        static CONFIG_FOLDER: OnceLock<tempfile::TempDir> = OnceLock::new();
        static NEXT_ID: AtomicU64 = AtomicU64::new(9_000_000_000);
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
        looks_at_build: Cell<u32>,
        requests: RefCell<Vec<UpdateRequest>>,
        downloads: Cell<u32>,
        refuses: Cell<bool>,
        is_offline: Cell<bool>,
        sends_damaged_files: Cell<bool>,
        lost_the_file: Cell<bool>,
        fails_builds: Cell<bool>,
    }

    impl FakeSite {
        fn pack(&self, workshop_id: u64) -> Pack {
            Pack {
                pack_id: format!("p{workshop_id}"),
                name: format!("Pack {workshop_id}"),
                workshop_id: Some(workshop_id),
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
            self.requests.borrow_mut().push(request.clone());
            self.looks_at_build.set(0);
            let built_on = request.recipe.as_ref().and_then(|recipe| recipe["version"].as_str());
            let is_current = built_on == Some(self.release.borrow().as_str());
            let status = if request.steam_release > Some(self.steam_release.get()) {
                UpdateStatus::Waiting
            } else if request.to_pack.is_none() && !request.missing && is_current {
                UpdateStatus::Current
            } else if self.refuses.get() {
                UpdateStatus::NeedsEditor
            } else if request.check_only {
                UpdateStatus::Outdated
            } else {
                UpdateStatus::Queued
            };
            let target = request.to_pack.as_ref().map(|pack| pack[1..].parse().unwrap());
            Ok(UpdateResponse {
                status,
                detail: Some("Reason.".into()),
                job_id: Some("job".into()),
                skipped: vec!["Skipped pick".into()],
                pack: self.pack(target.unwrap_or(request.workshop_id)),
            })
        }

        fn build(&self, _: &str) -> Result<Build> {
            self.looks_at_build.set(self.looks_at_build.get() + 1);
            let status = match self.looks_at_build.get() {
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
            if self.lost_the_file.get() {
                bail!(ApiError::BuildNotFound);
            }
            write_build(to, &self.release.borrow());
            api::sha256_of_file(to)
        }
    }

    fn other_pack(workshop_id: u64) -> u64 {
        workshop_id + 1_000_000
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
                looks_at_build: Cell::default(),
                requests: RefCell::default(),
                downloads: Cell::default(),
                refuses: Cell::default(),
                is_offline: Cell::default(),
                sends_damaged_files: Cell::default(),
                lost_the_file: Cell::default(),
                fails_builds: Cell::default(),
            };
            let updater = Updater::new(site, temp.path().into(), |_, _| {});
            let settings = Settings { packs: BTreeMap::from([(workshop_id, mode)]) };
            let pc = Self { temp, workshop_id, updater, settings };
            fs::create_dir_all(pc.folder()).unwrap();
            write_build(&pc.build_path(), "r1");
            pc.set_steam_release(1);
            pc
        }

        fn folder(&self) -> PathBuf {
            steam::pack_folder(self.temp.path(), self.workshop_id)
        }

        fn build_path(&self) -> PathBuf {
            self.folder().join(format!("{}.vpk", self.workshop_id))
        }

        fn set_steam_release(&self, release: u64) {
            let record = format!(
                r#""AppWorkshop" {{ "WorkshopItemsInstalled" {{ "{}" {{ "timeupdated" "{release}" }} }} }}"#,
                self.workshop_id
            );
            fs::write(self.temp.path().join("steamapps/workshop/appworkshop_730.acf"), record).unwrap();
        }

        fn steam_downloads(&self, release: u64) {
            write_official_set(&self.folder(), self.workshop_id);
            self.set_steam_release(release);
        }

        fn site_publishes(&mut self, release: &str, steam_release: u64) {
            *self.site().release.borrow_mut() = release.into();
            self.site().steam_release.set(steam_release);
            self.updater.pack_list_due = Instant::now();
            self.skip_pause();
        }

        fn skip_pause(&mut self) {
            self.updater.session(self.workshop_id).pause = None;
        }

        fn site(&self) -> &FakeSite {
            &self.updater.api
        }

        fn tick(&mut self) -> Option<PackState> {
            let statuses = self.updater.tick(&self.settings);
            statuses
                .into_iter()
                .find(|status| status.workshop_id == self.workshop_id)
                .map(|status| status.state)
        }

        /// Looks until nothing is moving any more.
        fn settle(&mut self) -> Option<PackState> {
            (0..8).map(|_| self.tick()).last().unwrap()
        }

        fn installed_version(&self) -> String {
            let recipe = vpk::read_recipe(&self.build_path()).unwrap().unwrap();
            recipe["version"].as_str().unwrap().to_string()
        }

        fn assert_only_the_build_is_left(&self) {
            assert_eq!(file_names(&self.folder()), [format!("{}.vpk", self.workshop_id)]);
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
        let name = format!("Pack {}", pc.workshop_id);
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
    fn a_pack_in_use_is_updated_once_the_game_lets_go() {
        let mut pc = TestPc::new(UpdateMode::Automatic);
        pc.settle();
        pc.site_publishes("r2", 1);
        let in_use = File::open(pc.build_path()).unwrap();
        assert_eq!(pc.settle(), Some(PackState::InUse));
        assert_eq!((pc.installed_version().as_str(), pc.site().downloads.get()), ("r1", 0));
        drop(in_use);
        assert_eq!(pc.settle(), Some(PackState::Current));
        assert_eq!((pc.installed_version().as_str(), pc.request_count()), ("r2", 2));
        pc.assert_only_the_build_is_left();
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
        pc.skip_pause();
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
        pc.skip_pause();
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
    fn changes_are_copied_to_another_pack_and_the_first_stays() {
        let mut pc = TestPc::new(UpdateMode::Off);
        pc.tick();
        let to_id = other_pack(pc.workshop_id);
        pc.settings.packs.insert(to_id, UpdateMode::Off);
        pc.updater.copy_changes(pc.workshop_id, &format!("p{to_id}")).unwrap();
        pc.settle();
        assert_eq!(file_names(&steam::pack_folder(pc.temp.path(), to_id)), [format!("{to_id}.vpk")]);
        assert_eq!(pc.installed_version(), "r1");
        let notices = pc.updater.take_notices();
        assert!(matches!(&notices[..], [Notice::Updated { name, .. }] if *name == format!("Pack {to_id}")));
    }

    #[test]
    fn waits_longer_after_each_failure() {
        let minutes = [1, 2, 3, 7, 1000].map(|failures| retry_delay(failures).as_secs() / 60);
        assert_eq!(minutes, [1, 2, 4, 60, 60]);
    }
}
