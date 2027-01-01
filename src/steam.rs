//! Finds CS2's workshop folder and the pack releases Steam has downloaded.

use std::fs;
use std::path::{Path, PathBuf};

use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
use winreg::{RegKey, HKEY};

use crate::storage::environment;
use crate::vdf::{self, Value};

const CS2_APP_ID: u32 = 730;

/// The Steam library CS2 is installed in.
pub fn find_library() -> Option<PathBuf> {
    if let Some(library) = environment("VPKEDITOR_LIBRARY") {
        return Some(library.into());
    }
    library_with_cs2(&steam_folder()?)
}

/// Steam keeps a manifest of each game in the library it is installed in.
fn library_with_cs2(steam_folder: &Path) -> Option<PathBuf> {
    let manifest = format!("steamapps/appmanifest_{CS2_APP_ID}.acf");
    libraries(steam_folder).into_iter().find(|library| library.join(&manifest).is_file())
}

/// Steam writes its own folder to the registry.
fn steam_folder() -> Option<PathBuf> {
    let from_registry = |hive: HKEY, key: &str, value: &str| {
        let key = RegKey::predef(hive).open_subkey(key).ok()?;
        key.get_value::<String, _>(value).ok()
    };
    [
        from_registry(HKEY_CURRENT_USER, r"Software\Valve\Steam", "SteamPath"),
        from_registry(HKEY_LOCAL_MACHINE, r"SOFTWARE\WOW6432Node\Valve\Steam", "InstallPath"),
        from_registry(HKEY_LOCAL_MACHINE, r"SOFTWARE\Valve\Steam", "InstallPath"),
    ]
    .into_iter()
    .flatten()
    .map(PathBuf::from)
    .find(|folder| folder.join("steamapps").is_dir())
}

fn libraries(steam_folder: &Path) -> Vec<PathBuf> {
    let mut libraries = vec![steam_folder.to_path_buf()];
    let document = fs::read_to_string(steam_folder.join("steamapps/libraryfolders.vdf"))
        .ok()
        .and_then(|text| vdf::parse(&text).ok())
        .unwrap_or_default();
    if let Some(folders) = document.object("libraryfolders") {
        let paths = folders.values().filter_map(|folder| match folder {
            Value::Object(folder) => folder.text("path"),
            Value::Text(path) => Some(path),
        });
        libraries.extend(paths.map(PathBuf::from).filter(|path| path.is_absolute()));
    }
    libraries
}

pub fn pack_folder(library: &Path, workshop_id: u64) -> PathBuf {
    library.join(format!("steamapps/workshop/content/{CS2_APP_ID}/{workshop_id}"))
}

/// Where Steam notes which workshop items it has downloaded.
fn workshop_record(library: &Path) -> PathBuf {
    library.join(format!("steamapps/workshop/appworkshop_{CS2_APP_ID}.acf"))
}

/// When the release Steam has of this item was published, in Unix seconds.
pub fn installed_release(library: &Path, workshop_id: u64) -> Option<u64> {
    let document = vdf::parse(&fs::read_to_string(workshop_record(library)).ok()?).ok()?;
    document
        .object("AppWorkshop")?
        .object("WorkshopItemsInstalled")?
        .object(&workshop_id.to_string())?
        .text("timeupdated")?
        .parse()
        .ok()
}

#[cfg(test)]
pub mod fixture {
    use std::collections::BTreeMap;

    use super::*;

    /// Made up, and any number works: names and paths in tests are built from it.
    pub const WORKSHOP_ID: u64 = 9_000_000_000;

    /// `releases` holds the workshop id and release of each item Steam has.
    pub fn write_workshop_record(library: &Path, releases: &BTreeMap<u64, u64>) {
        let record = workshop_record(library);
        fs::create_dir_all(record.parent().unwrap()).unwrap();
        let items: String = releases
            .iter()
            .map(|(id, release)| format!(r#""{id}" {{ "timeupdated" "{release}" }} "#))
            .collect();
        let text = format!(r#""AppWorkshop" {{ "WorkshopItemsInstalled" {{ {items}}} }}"#);
        fs::write(record, text).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::fixture::{write_workshop_record, WORKSHOP_ID};
    use super::*;

    #[test]
    fn finds_every_library_and_the_one_with_cs2() {
        let temp = tempfile::tempdir().unwrap();
        let steam = temp.path().join("Steam");
        let other = temp.path().join("Games");
        fs::create_dir_all(steam.join("steamapps")).unwrap();
        let list = format!(
            r#""libraryfolders" {{ "0" {{ "path" "{}" }} "1" {{ "path" "relative" }} }}"#,
            other.display().to_string().replace('\\', r"\\")
        );
        fs::write(steam.join("steamapps/libraryfolders.vdf"), list).unwrap();
        assert_eq!(libraries(&steam), [steam.clone(), other.clone()]);

        assert_eq!(library_with_cs2(&steam), None);
        fs::create_dir_all(other.join("steamapps")).unwrap();
        fs::write(other.join(format!("steamapps/appmanifest_{CS2_APP_ID}.acf")), "").unwrap();
        assert_eq!(library_with_cs2(&steam), Some(other));
    }

    #[test]
    fn reads_the_release_steam_has() {
        let temp = tempfile::tempdir().unwrap();
        let release = 1_798_695_634;
        assert_eq!(installed_release(temp.path(), WORKSHOP_ID), None);
        write_workshop_record(temp.path(), &BTreeMap::from([(WORKSHOP_ID, release)]));
        assert_eq!(installed_release(temp.path(), WORKSHOP_ID), Some(release));
        assert_eq!(installed_release(temp.path(), WORKSHOP_ID + 1), None);
    }
}
