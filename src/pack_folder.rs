//! One pack's workshop folder, which should hold the player's build and none of Steam's files.

use std::cmp::Reverse;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, ErrorKind, Read};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
use windows_sys::Win32::Storage::FileSystem::DELETE;
use zip::ZipArchive;

use crate::vpk;

/// Steam's note about the upload, which belongs to its pack files.
const PUBLISH_DATA: &str = "publish_data.txt";
const WORK_FOLDER: &str = ".vpkeditor-tmp";
pub const DAMAGED: &str = "The download arrived damaged and was thrown away.";
const ZIP_SIGNATURE: [u8; 4] = *b"PK\x03\x04";

/// CS2 holds a pack open only while it is on a server that uses it.
#[derive(Debug)]
pub struct PackInUse;

impl fmt::Display for PackInUse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("The pack is in use.")
    }
}

impl std::error::Error for PackInUse {}

/// Tells whether a file is still the one seen before.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStamp {
    pub size: u64,
    pub modified: u64,
}

impl FileStamp {
    pub fn of(path: &Path) -> Option<Self> {
        let metadata = fs::metadata(path).ok()?;
        let modified = metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
        Some(Self { size: metadata.len(), modified: modified.as_secs() })
    }
}

pub type Snapshot = Vec<(PathBuf, Option<FileStamp>)>;

#[derive(Debug, Default)]
pub struct Contents {
    pub build: Option<PathBuf>,
    pub has_official_pack: bool,
    /// Every pack file that is not part of the player's build.
    pub leftovers: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct PackFolder {
    path: PathBuf,
    workshop_id: u64,
}

impl PackFolder {
    pub fn new(path: PathBuf, workshop_id: u64) -> Self {
        Self { path, workshop_id }
    }

    pub fn exists(&self) -> bool {
        self.path.is_dir()
    }

    /// Tells the player's build from other packs by the recipe that only builds from the site carry.
    pub fn inspect(&self) -> Result<Contents> {
        let mut contents = Contents::default();
        let mut builds = Vec::new();
        for name in [vpk::index_name(self.workshop_id), vpk::single_name(self.workshop_id)] {
            let path = self.path.join(name);
            if !is_readable(&path)? {
                continue;
            }
            match vpk::Directory::read(&path) {
                Ok(directory) if directory.has_recipe() => builds.push((path, directory)),
                Ok(_) => contents.has_official_pack = true,
                Err(_) => {}
            }
        }
        // The player may have put a newer build next to an older one.
        builds.sort_by_key(|(path, _)| Reverse(FileStamp::of(path).map(|stamp| stamp.modified)));

        let mut build_files = Vec::new();
        if let Some((path, directory)) = builds.into_iter().next() {
            build_files = directory.part_paths();
            build_files.push(path.clone());
            contents.build = Some(path);
        }
        contents.leftovers = self.pack_files();
        contents.leftovers.retain(|file| !build_files.contains(file));
        Ok(contents)
    }

    fn pack_files(&self) -> Vec<PathBuf> {
        let mut files: Vec<_> = fs::read_dir(&self.path)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| {
                let name = entry.file_name();
                entry.path().is_file() && name.to_str().is_some_and(|name| self.is_pack_file(name))
            })
            .map(|entry| entry.path())
            .collect();
        files.sort();
        files
    }

    fn is_pack_file(&self, name: &str) -> bool {
        let id = self.workshop_id.to_string();
        let suffix = name.strip_prefix(&id).and_then(|rest| rest.strip_suffix(vpk::EXTENSION));
        name == PUBLISH_DATA
            || suffix.is_some_and(|suffix| {
                suffix.is_empty() || suffix.strip_prefix('_').is_some_and(is_set_member)
            })
    }

    pub fn snapshot(&self) -> Snapshot {
        self.pack_files()
            .into_iter()
            .map(|file| {
                let stamp = FileStamp::of(&file);
                (file, stamp)
            })
            .collect()
    }

    pub fn ensure_not_in_use(&self) -> Result<()> {
        ensure_not_in_use(&self.pack_files())
    }

    /// Where to save a download: on the same drive, so installing it is only a rename.
    pub fn download_path(&self) -> Result<PathBuf> {
        let folder = self.incoming_folder();
        fs::create_dir_all(&folder)
            .with_context(|| format!("{} cannot be written to.", self.path.display()))?;
        Ok(folder.join("download"))
    }

    fn incoming_folder(&self) -> PathBuf {
        self.path.join(WORK_FOLDER).join("new")
    }

    fn replaced_folder(&self) -> PathBuf {
        self.path.join(WORK_FOLDER).join("old")
    }

    /// Turns a download into pack files named after the folder. Builds over 2 GB arrive as a zipped set.
    pub fn unpack(&self, download: &Path) -> Result<Vec<PathBuf>> {
        let mut signature = [0; 4];
        File::open(download)?.read_exact(&mut signature).context("The download is empty.")?;
        if signature == ZIP_SIGNATURE {
            return self.unpack_set(download);
        }
        let file = self.incoming_folder().join(vpk::single_name(self.workshop_id));
        fs::rename(download, &file)?;
        vpk::verify(&file).context(DAMAGED)?;
        Ok(vec![file])
    }

    fn unpack_set(&self, download: &Path) -> Result<Vec<PathBuf>> {
        let mut archive = ZipArchive::new(BufReader::new(File::open(download)?))?;
        let mut files = Vec::new();
        for index in 0..archive.len() {
            let mut member = archive.by_index(index)?;
            let name = member.name()?;
            let suffix = name
                .strip_suffix(vpk::EXTENSION)
                .and_then(|stem| stem.rsplit_once('_'))
                .map(|(_, suffix)| suffix)
                .filter(|suffix| is_set_member(suffix))
                .with_context(|| format!("The download holds an unexpected file: {name}"))?;
            let file =
                self.incoming_folder().join(format!("{}_{suffix}{}", self.workshop_id, vpk::EXTENSION));
            io::copy(&mut member, &mut File::create(&file)?)?;
            files.push(file);
        }
        drop(archive);
        fs::remove_file(download)?;
        let index = self.incoming_folder().join(vpk::index_name(self.workshop_id));
        vpk::verify(&index).context(DAMAGED)?;
        Ok(files)
    }

    /// Replaces every pack file in the folder, or changes nothing if that fails.
    pub fn install(&self, new_files: &[PathBuf]) -> Result<()> {
        let mut old_files = self.pack_files();
        ensure_not_in_use(&old_files)?;
        let replaced = self.replaced_folder();
        fs::create_dir_all(&replaced)?;

        // CS2 only sees a set through its index, so that leaves first and arrives last.
        old_files.sort_by_key(|file| Reverse(is_index(file)));
        let mut new_files = new_files.to_vec();
        new_files.sort_by_key(|file| is_index(file));
        let moves = old_files
            .into_iter()
            .map(|file| (moved_to(&file, &replaced), file))
            .chain(new_files.into_iter().map(|file| (moved_to(&file, &self.path), file)));

        let mut done: Vec<(PathBuf, PathBuf)> = Vec::new();
        for (to, from) in moves {
            if let Err(error) = fs::rename(&from, &to) {
                for (to, from) in done.iter().rev() {
                    fs::rename(to, from)
                        .with_context(|| format!("{} could not be put back.", from.display()))?;
                }
                // The game can take the pack between the check above and this.
                ensure!(!is_in_use(&error), PackInUse);
                bail!("{} could not be replaced ({error}).", from.display());
            }
            done.push((to, from));
        }
        // The build is in place, so what cannot be deleted now is left for the next recovery.
        let _ = fs::remove_dir_all(&replaced).and_then(|()| fs::remove_dir_all(self.path.join(WORK_FOLDER)));
        Ok(())
    }

    /// Cleans up after an install that was cut off, for example by a power cut.
    pub fn recover(&self) -> Result<()> {
        let work_folder = self.path.join(WORK_FOLDER);
        if !work_folder.is_dir() {
            return Ok(());
        }
        // New files move in last, so an empty folder means that all of them arrived.
        let all_installed =
            fs::read_dir(self.incoming_folder()).is_ok_and(|mut files| files.next().is_none());
        if !all_installed {
            let mut replaced: Vec<_> = fs::read_dir(self.replaced_folder())
                .into_iter()
                .flatten()
                .flatten()
                .map(|entry| entry.path())
                .collect();
            replaced.sort_by_key(|file| is_index(file));
            for file in replaced {
                fs::rename(&file, moved_to(&file, &self.path))
                    .with_context(|| format!("{} could not be put back.", file.display()))?;
            }
        }
        fs::remove_dir_all(&work_folder).context("An unfinished update could not be cleaned up.")
    }
}

/// Removes all of the files, or none if one is in use.
pub fn remove_files(files: &[PathBuf]) -> Result<()> {
    ensure_not_in_use(files)?;
    let mut files = files.to_vec();
    files.sort_by_key(|file| Reverse(is_index(file)));
    for file in files {
        fs::remove_file(&file).with_context(|| format!("{} could not be removed.", file.display()))?;
    }
    Ok(())
}

/// Asks Windows for the right to move each file, which it refuses while CS2 has one open.
fn ensure_not_in_use(files: &[PathBuf]) -> Result<()> {
    for file in files {
        match OpenOptions::new().access_mode(DELETE).open(file) {
            Err(error) if is_in_use(&error) => bail!(PackInUse),
            Err(error) if error.kind() != ErrorKind::NotFound => {
                bail!("{} cannot be replaced ({error}).", file.display())
            }
            _ => {}
        }
    }
    Ok(())
}

/// False when there is no such file; an error when it is there but cannot be read right now.
fn is_readable(path: &Path) -> Result<bool> {
    match File::open(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) if is_in_use(&error) => bail!(PackInUse),
        Err(error) => bail!("{} cannot be read ({error}).", path.display()),
    }
}

fn is_in_use(error: &io::Error) -> bool {
    error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32)
}

fn is_set_member(suffix: &str) -> bool {
    suffix == "dir" || (suffix.len() == 3 && suffix.bytes().all(|byte| byte.is_ascii_digit()))
}

pub fn is_index(file: &Path) -> bool {
    file.to_string_lossy().ends_with(vpk::INDEX_SUFFIX)
}

fn moved_to(file: &Path, folder: &Path) -> PathBuf {
    folder.join(file.file_name().unwrap_or_default())
}

#[cfg(test)]
pub mod fixture {
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

    use super::*;
    use crate::vpk::fixture::write_vpk;

    /// Opens a pack the way CS2 does: others may read it, but not move or delete it.
    pub fn open_like_cs2(path: &Path) -> File {
        OpenOptions::new().read(true).share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE).open(path).unwrap()
    }

    pub fn file_names(folder: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    pub fn write_build(path: &Path, version: &str) {
        let recipe = format!(r#"{{"version":"{version}"}}"#);
        write_vpk(path, &[(vpk::RECIPE_PATH, recipe.as_bytes())]);
    }

    pub fn write_official_set(folder: &Path, workshop_id: u64) {
        let index = folder.join(vpk::index_name(workshop_id));
        write_vpk(&index, &[("a/official.txt", b"official")]);
        fs::write(folder.join(vpk::part_name(workshop_id, 0)), "part").unwrap();
        fs::write(folder.join(PUBLISH_DATA), "note").unwrap();
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::time::{Duration, SystemTime};

    use zip::write::SimpleFileOptions;
    use zip::ZipWriter;

    use super::fixture::{file_names, open_like_cs2, write_build, write_official_set};
    use super::*;
    use crate::steam::fixture::WORKSHOP_ID;
    use crate::vpk::fixture::{write_vpk_set, TestFile};

    fn build_name() -> String {
        vpk::single_name(WORKSHOP_ID)
    }

    fn index_name() -> String {
        vpk::index_name(WORKSHOP_ID)
    }

    fn backup_name() -> String {
        format!("{}.bak", build_name())
    }

    struct TestFolder {
        temp: tempfile::TempDir,
        folder: PackFolder,
    }

    impl TestFolder {
        fn empty() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let folder = PackFolder::new(temp.path().into(), WORKSHOP_ID);
            Self { temp, folder }
        }

        /// A build, the set Steam put next to it, and a file that is none of our business.
        fn after_steam_update() -> Self {
            let test = Self::empty();
            write_build(&test.path(&build_name()), "old");
            write_official_set(test.temp.path(), WORKSHOP_ID);
            fs::write(test.path(&backup_name()), "backup").unwrap();
            test
        }

        fn path(&self, name: &str) -> PathBuf {
            self.temp.path().join(name)
        }

        fn names(&self) -> Vec<String> {
            file_names(self.temp.path())
        }
    }

    fn zip_with(path: &Path, files: &[(&str, &[u8])]) {
        let mut zip = ZipWriter::new(File::create(path).unwrap());
        for (name, data) in files {
            zip.start_file(*name, SimpleFileOptions::default()).unwrap();
            zip.write_all(data).unwrap();
        }
        zip.finish().unwrap();
    }

    #[test]
    fn removes_only_what_steam_left() {
        let test = TestFolder::after_steam_update();
        let contents = test.folder.inspect().unwrap();
        assert_eq!(contents.build, Some(test.path(&build_name())));
        assert!(contents.has_official_pack);
        remove_files(&contents.leftovers).unwrap();
        assert_eq!(test.names(), [build_name(), backup_name()]);
        assert!(test.folder.inspect().unwrap().leftovers.is_empty());
    }

    #[test]
    fn the_newer_of_two_builds_counts() {
        let test = TestFolder::empty();
        write_build(&test.path(&index_name()), "a");
        write_build(&test.path(&build_name()), "b");
        for (newer, older) in [(build_name(), index_name()), (index_name(), build_name())] {
            let hour_ago = SystemTime::now() - Duration::from_secs(3600);
            let set_modified = |name: &str, time| {
                let file = OpenOptions::new().write(true).open(test.path(name));
                file.unwrap().set_modified(time).unwrap();
            };
            set_modified(&older, hour_ago);
            set_modified(&newer, SystemTime::now());
            let contents = test.folder.inspect().unwrap();
            assert_eq!(contents.build, Some(test.path(&newer)));
            assert_eq!(contents.leftovers, [test.path(&older)]);
        }
    }

    #[test]
    fn a_large_build_replaces_everything_with_its_own_set() {
        let test = TestFolder::after_steam_update();
        let index = test.path("index");
        let (part, part_data) = (1, b"part one");
        let files = [
            TestFile { path: vpk::RECIPE_PATH, data: b"{}", part: None },
            TestFile { path: "a/b.txt", data: part_data, part: Some(part) },
        ];
        write_vpk_set(&index, &files);
        let index_data = fs::read(&index).unwrap();
        fs::remove_file(index).unwrap();

        let download = test.folder.download_path().unwrap();
        // The site names the files after the build, not after the workshop item.
        let (index_file, part_file) = (vpk::index_name("build"), vpk::part_name("build", part));
        zip_with(&download, &[(&index_file, &index_data), (&part_file, part_data)]);
        let unpacked = test.folder.unpack(&download).unwrap();
        test.folder.install(&unpacked).unwrap();
        assert_eq!(test.names(), [backup_name(), vpk::part_name(WORKSHOP_ID, part), index_name()]);
        assert!(test.folder.inspect().unwrap().leftovers.is_empty());
    }

    #[test]
    fn refuses_a_zip_with_other_files() {
        for name in ["../pack_dir.vpk.exe", r"..\evil_dir.dll", "readme.txt"] {
            let test = TestFolder::empty();
            let download = test.folder.download_path().unwrap();
            zip_with(&download, &[(name, b"x")]);
            assert!(test.folder.unpack(&download).is_err(), "{name}");
        }
    }

    #[test]
    fn a_pack_in_use_is_left_alone() {
        let test = TestFolder::after_steam_update();
        let names = test.names();
        let leftovers = test.folder.inspect().unwrap().leftovers;
        let in_use = open_like_cs2(&test.path(&vpk::part_name(WORKSHOP_ID, 0)));
        assert!(remove_files(&leftovers).unwrap_err().is::<PackInUse>());

        let download = test.folder.download_path().unwrap();
        write_build(&download, "new");
        let unpacked = test.folder.unpack(&download).unwrap();
        let error = test.folder.install(&unpacked).unwrap_err();
        assert!(error.is::<PackInUse>());
        test.folder.recover().unwrap();
        assert_eq!(test.names(), names);
        drop(in_use);
    }

    #[test]
    fn a_locked_build_is_not_mistaken_for_a_missing_one() {
        let test = TestFolder::after_steam_update();
        let lock = OpenOptions::new().read(true).share_mode(0).open(test.path(&build_name())).unwrap();
        assert!(test.folder.inspect().unwrap_err().is::<PackInUse>());
        drop(lock);
        assert!(test.folder.inspect().unwrap().build.is_some());
    }

    #[test]
    fn an_install_cut_off_anywhere_loses_nothing() {
        let names = TestFolder::after_steam_update().names();
        for moved in 0..=4 {
            let test = TestFolder::after_steam_update();
            let download = test.folder.download_path().unwrap();
            write_build(&download.with_file_name(build_name()), "new");
            fs::create_dir_all(test.folder.replaced_folder()).unwrap();
            for file in test.folder.pack_files().iter().take(moved) {
                fs::rename(file, moved_to(file, &test.folder.replaced_folder())).unwrap();
            }
            test.folder.recover().unwrap();
            assert_eq!(test.names(), names, "{moved} files moved");
        }
    }

    #[test]
    fn a_finished_install_is_kept() {
        let test = TestFolder::empty();
        write_build(&test.path(&build_name()), "new");
        test.folder.download_path().unwrap();
        fs::create_dir_all(test.folder.replaced_folder()).unwrap();
        write_official_set(&test.folder.replaced_folder(), WORKSHOP_ID);
        test.folder.recover().unwrap();
        assert_eq!(test.names(), [build_name()]);
    }
}
