//! What the app keeps in `%APPDATA%\VpkEditor`: settings, the sign-in and a record of each pack.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::{env, ptr, slice};

use anyhow::{ensure, Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Cryptography::{CryptProtectData, CryptUnprotectData, CRYPT_INTEGER_BLOB};

use crate::pack_folder::FileStamp;

const DEFAULT_API: &str = "https://api.vpkeditor.xyz";
const DEFAULT_SITE: &str = "https://vpkeditor.xyz";
const SETTINGS_FILE: &str = "settings.json";
const SIGN_IN_FILE: &str = "signin.bin";
const RECORDS_FOLDER: &str = "packs";

/// What to do when a pack has a new release.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateMode {
    Automatic,
    #[default]
    Ask,
    Off,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub packs: BTreeMap<u64, UpdateMode>,
}

impl Settings {
    pub fn load() -> Self {
        app_folder().ok().and_then(|folder| read_json(&folder.join(SETTINGS_FILE))).unwrap_or_default()
    }

    pub fn save(&self) -> Result<()> {
        write_file(&app_folder()?.join(SETTINGS_FILE), &serde_json::to_vec_pretty(self)?)
    }

    pub fn update_mode(&self, workshop_id: u64) -> UpdateMode {
        self.packs.get(&workshop_id).copied().unwrap_or_default()
    }
}

/// A build the site is making for a pack folder.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingBuild {
    pub job_id: String,
    pub site_release: String,
    pub steam_release: Option<u64>,
    pub skipped: Vec<String>,
    /// The player asked for this build, so it is finished whatever the update mode is.
    pub requested: bool,
}

/// What is known about the build in one pack folder.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PackRecord {
    /// Shown while the site cannot be reached.
    pub name: Option<String>,
    /// The site's job, if the app installed the build itself.
    pub job_id: Option<String>,
    /// Kept so the player's changes survive Steam deleting the build.
    pub recipe: Option<Value>,
    pub file: Option<FileStamp>,
    pub site_release: Option<String>,
    pub steam_release: Option<u64>,
    pub pending: Option<PendingBuild>,
}

impl PackRecord {
    pub fn load(workshop_id: u64) -> Self {
        record_path(workshop_id).ok().and_then(|path| read_json(&path)).unwrap_or_default()
    }

    pub fn save(&self, workshop_id: u64) -> Result<()> {
        write_file(&record_path(workshop_id)?, &serde_json::to_vec(self)?)
    }

    pub fn known_ids() -> Vec<u64> {
        app_folder()
            .and_then(|folder| Ok(fs::read_dir(folder.join(RECORDS_FOLDER))?))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name();
                name.to_str()?.strip_suffix(".json")?.parse().ok()
            })
            .collect()
    }
}

fn record_path(workshop_id: u64) -> Result<PathBuf> {
    Ok(app_folder()?.join(RECORDS_FOLDER).join(format!("{workshop_id}.json")))
}

pub fn environment(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}

pub fn api_url() -> String {
    environment("VPKEDITOR_API").unwrap_or_else(|| DEFAULT_API.into())
}

pub fn site_url() -> String {
    environment("VPKEDITOR_SITE").unwrap_or_else(|| DEFAULT_SITE.into())
}

pub fn save_key(key: &str) -> Result<()> {
    write_file(&app_folder()?.join(SIGN_IN_FILE), &encrypt(key.as_bytes())?)
}

pub fn load_key() -> Option<String> {
    environment("VPKEDITOR_TOKEN").or_else(|| {
        let encrypted = fs::read(app_folder().ok()?.join(SIGN_IN_FILE)).ok()?;
        String::from_utf8(decrypt(&encrypted).ok()?).ok()
    })
}

pub fn delete_key() -> Result<()> {
    let path = app_folder()?.join(SIGN_IN_FILE);
    if path.exists() {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn app_folder() -> Result<PathBuf> {
    if let Some(folder) = environment("VPKEDITOR_CONFIG_DIR") {
        return Ok(folder.into());
    }
    let app_data = environment("APPDATA").context("Windows has no app data folder.")?;
    Ok(Path::new(&app_data).join("VpkEditor"))
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// Writes beside the file and renames, so a crash never leaves half a file.
fn write_file(path: &Path, data: &[u8]) -> Result<()> {
    let write = || {
        if let Some(folder) = path.parent() {
            fs::create_dir_all(folder)?;
        }
        let temporary = path.with_extension("tmp");
        let mut file = File::create(&temporary)?;
        file.write_all(data)?;
        file.sync_all()?;
        fs::rename(&temporary, path)
    };
    write().with_context(|| format!("{} could not be saved.", path.display()))
}

fn encrypt(data: &[u8]) -> Result<Vec<u8>> {
    let input = data_blob(data)?;
    let mut output = empty_blob();
    // SAFETY: the blobs outlive the call, and the unused arguments may be null.
    let succeeded = unsafe {
        CryptProtectData(
            &raw const input,
            ptr::null(),
            ptr::null(),
            ptr::null(),
            ptr::null(),
            0,
            &raw mut output,
        )
    };
    ensure!(succeeded != 0, "Windows could not encrypt the sign-in.");
    Ok(take_blob(&output))
}

fn decrypt(data: &[u8]) -> Result<Vec<u8>> {
    let input = data_blob(data)?;
    let mut output = empty_blob();
    // SAFETY: the blobs outlive the call, and the unused arguments may be null.
    let succeeded = unsafe {
        CryptUnprotectData(
            &raw const input,
            ptr::null_mut(),
            ptr::null(),
            ptr::null(),
            ptr::null(),
            0,
            &raw mut output,
        )
    };
    ensure!(succeeded != 0, "Windows could not decrypt the sign-in.");
    Ok(take_blob(&output))
}

fn data_blob(data: &[u8]) -> Result<CRYPT_INTEGER_BLOB> {
    Ok(CRYPT_INTEGER_BLOB { cbData: data.len().try_into()?, pbData: data.as_ptr().cast_mut() })
}

fn empty_blob() -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB { cbData: 0, pbData: ptr::null_mut() }
}

fn take_blob(blob: &CRYPT_INTEGER_BLOB) -> Vec<u8> {
    // SAFETY: Windows filled the blob with cbData bytes, which are ours to free once.
    unsafe {
        let data = slice::from_raw_parts(blob.pbData, blob.cbData as usize).to_vec();
        LocalFree(blob.pbData.cast::<c_void>());
        data
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::steam::fixture::WORKSHOP_ID;

    #[test]
    fn the_key_is_stored_encrypted() {
        let encrypted = encrypt(b"a secret key").unwrap();
        assert!(!encrypted.windows(6).any(|part| part == b"secret"));
        assert_eq!(decrypt(&encrypted).unwrap(), b"a secret key");
        assert!(decrypt(b"something else").is_err());
    }

    #[test]
    fn a_pack_asks_first_until_told_otherwise() {
        let saved = format!(r#"{{"packs":{{"{WORKSHOP_ID}":"automatic"}}}}"#);
        let settings: Settings = serde_json::from_str(&saved).unwrap();
        assert_eq!(settings.update_mode(WORKSHOP_ID), UpdateMode::Automatic);
        assert_eq!(settings.update_mode(WORKSHOP_ID + 1), UpdateMode::Ask);
    }

    #[test]
    fn a_file_is_replaced_whole() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("folder").join("file.json");
        write_file(&path, b"first").unwrap();
        write_file(&path, b"second").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second");
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }
}
