//! Reads VPK files: checks that a pack is whole and finds the recipe a build carries.

use std::collections::BTreeSet;
use std::fmt::Display;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;

const SIGNATURE: u32 = 0x55AA_1234;
const ENTRY_TERMINATOR: u16 = 0xFFFF;
/// Marks an entry whose data is in the index file itself.
const STORED_IN_INDEX: u16 = 0x7FFF;
const MAX_TREE_SIZE: u32 = 256 * 1024 * 1024;
pub const RECIPE_PATH: &str = "vpkeditor/preset.json";
const OLD_RECIPE_PATH: &str = "vpkstuff/preset.json";
pub const EXTENSION: &str = ".vpk";
pub const INDEX_SUFFIX: &str = "_dir.vpk";

/// `id.vpk`, a pack in one file.
pub fn single_name(id: impl Display) -> String {
    format!("{id}{EXTENSION}")
}

/// `id_dir.vpk`, the index of a pack in several files.
pub fn index_name(id: impl Display) -> String {
    format!("{id}{INDEX_SUFFIX}")
}

/// `id_000.vpk`, one of the files an index refers to.
pub fn part_name(id: impl Display, part: u16) -> String {
    format!("{id}_{part:03}{EXTENSION}")
}

#[derive(Debug)]
struct Entry {
    path: String,
    crc: u32,
    preload: Vec<u8>,
    archive: u16,
    offset: u32,
    length: u32,
}

/// The file list of a pack, read from its `.vpk` or `_dir.vpk`.
#[derive(Debug)]
pub struct Directory {
    path: PathBuf,
    data_start: u64,
    entries: Vec<Entry>,
}

impl Directory {
    pub fn read(path: &Path) -> Result<Self> {
        let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        Self::parse(path, file).with_context(|| format!("{} is not a readable VPK", path.display()))
    }

    fn parse(path: &Path, file: File) -> Result<Self> {
        let file_size = file.metadata()?.len();
        let mut reader = BufReader::new(file);
        ensure!(read_u32(&mut reader)? == SIGNATURE, "wrong signature");
        let header_size: u64 = match read_u32(&mut reader)? {
            1 => 12,
            2 => 28,
            version => bail!("unknown version {version}"),
        };
        let tree_size = read_u32(&mut reader)?;
        ensure!(tree_size <= MAX_TREE_SIZE, "implausible file list size");
        let data_start = header_size + u64::from(tree_size);
        ensure!(data_start <= file_size, "the file is truncated");

        reader.seek(SeekFrom::Start(header_size))?;
        let mut tree = vec![0; tree_size as usize];
        reader.read_exact(&mut tree)?;
        let entries = TreeReader { rest: &tree }.entries()?;
        ensure!(!entries.is_empty(), "it contains no files");
        Ok(Self { path: path.to_path_buf(), data_start, entries })
    }

    /// The numbered files that belong to this `_dir.vpk`.
    pub fn part_paths(&self) -> Vec<PathBuf> {
        let parts: BTreeSet<u16> = self.entries.iter().map(|entry| entry.archive).collect();
        parts.into_iter().filter_map(|part| self.part_path(part)).collect()
    }

    fn part_path(&self, part: u16) -> Option<PathBuf> {
        if part == STORED_IN_INDEX {
            return None;
        }
        let id = self.path.file_name()?.to_str()?.strip_suffix(INDEX_SUFFIX)?;
        Some(self.path.with_file_name(part_name(id, part)))
    }

    fn data_location(&self, entry: &Entry) -> Result<(PathBuf, u64)> {
        if entry.archive == STORED_IN_INDEX {
            return Ok((self.path.clone(), self.data_start + u64::from(entry.offset)));
        }
        let part = self.part_path(entry.archive).context("the pack refers to parts it cannot have")?;
        Ok((part, u64::from(entry.offset)))
    }

    /// Only builds made on the site carry a recipe.
    pub fn has_recipe(&self) -> bool {
        self.recipe_entry().is_some()
    }

    fn recipe_entry(&self) -> Option<&Entry> {
        [RECIPE_PATH, OLD_RECIPE_PATH]
            .iter()
            .find_map(|path| self.entries.iter().find(|entry| entry.path == *path))
    }

    fn read_entry(&self, entry: &Entry) -> Result<Vec<u8>> {
        let (path, offset) = self.data_location(entry)?;
        let mut file = File::open(&path).with_context(|| format!("opening {}", path.display()))?;
        file.seek(SeekFrom::Start(offset))?;
        let mut data = entry.preload.clone();
        let stored = file.take(entry.length.into()).read_to_end(&mut data)?;
        ensure!(stored == entry.length as usize, "{} is cut off", entry.path);
        Ok(data)
    }
}

pub fn read_recipe(path: &Path) -> Result<Option<Value>> {
    let directory = Directory::read(path)?;
    let Some(entry) = directory.recipe_entry() else {
        return Ok(None);
    };
    let recipe = serde_json::from_slice(&directory.read_entry(entry)?)?;
    Ok(Some(recipe))
}

/// Checks that every part is there and every file matches its checksum.
pub fn verify(path: &Path) -> Result<()> {
    let directory = Directory::read(path)?;
    let mut entries: Vec<&Entry> = directory.entries.iter().collect();
    entries.sort_by_key(|entry| (entry.archive, entry.offset));

    let mut open_part: Option<(PathBuf, File)> = None;
    let mut buffer = vec![0; 1 << 20];
    for entry in entries {
        let mut checksum = crc32fast::Hasher::new();
        checksum.update(&entry.preload);
        if entry.length > 0 {
            let (part, offset) = directory.data_location(entry)?;
            let file = match &mut open_part {
                Some((open, file)) if *open == part => file,
                slot => {
                    let file = File::open(&part).with_context(|| format!("opening {}", part.display()))?;
                    &mut slot.insert((part, file)).1
                }
            };
            file.seek(SeekFrom::Start(offset))?;
            let mut remaining = entry.length as usize;
            while remaining > 0 {
                let chunk = remaining.min(buffer.len());
                file.read_exact(&mut buffer[..chunk]).with_context(|| format!("reading {}", entry.path))?;
                checksum.update(&buffer[..chunk]);
                remaining -= chunk;
            }
        }
        ensure!(checksum.finalize() == entry.crc, "{} is damaged in {}", entry.path, path.display());
    }
    Ok(())
}

fn read_u32(reader: &mut impl Read) -> Result<u32> {
    let mut bytes = [0; 4];
    reader.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

struct TreeReader<'a> {
    rest: &'a [u8],
}

impl<'a> TreeReader<'a> {
    /// The tree is nested by extension, then folder, then name; an empty string ends each level.
    fn entries(mut self) -> Result<Vec<Entry>> {
        let mut entries = Vec::new();
        while let Some(extension) = self.name()? {
            while let Some(folder) = self.name()? {
                while let Some(name) = self.name()? {
                    entries.push(self.entry(&full_path(&folder, &name, &extension))?);
                }
            }
        }
        Ok(entries)
    }

    fn entry(&mut self, path: &str) -> Result<Entry> {
        let crc = self.u32()?;
        let preload_length = self.u16()?;
        let archive = self.u16()?;
        let offset = self.u32()?;
        let length = self.u32()?;
        ensure!(self.u16()? == ENTRY_TERMINATOR, "the file list is damaged at {path}");
        Ok(Entry {
            path: path.to_ascii_lowercase(),
            crc,
            preload: self.bytes(preload_length.into())?.to_vec(),
            archive,
            offset,
            length,
        })
    }

    fn bytes(&mut self, count: usize) -> Result<&'a [u8]> {
        let (bytes, rest) = self.rest.split_at_checked(count).context("the file list is cut off")?;
        self.rest = rest;
        Ok(bytes)
    }

    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.bytes(2)?.try_into()?))
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.bytes(4)?.try_into()?))
    }

    fn name(&mut self) -> Result<Option<String>> {
        let length = self.rest.iter().position(|&byte| byte == 0).context("the file list is cut off")?;
        let name = String::from_utf8_lossy(self.bytes(length)?).into_owned();
        self.bytes(1)?;
        Ok((!name.is_empty()).then_some(name))
    }
}

/// A single space stands for "no folder" and "no extension".
fn full_path(folder: &str, name: &str, extension: &str) -> String {
    let mut path = String::new();
    if folder != " " {
        path = format!("{folder}/");
    }
    path.push_str(name);
    if extension != " " {
        path.push('.');
        path.push_str(extension);
    }
    path
}

#[cfg(test)]
pub mod fixture {
    use super::*;

    pub struct TestFile<'a> {
        pub path: &'a str,
        pub data: &'a [u8],
        pub part: Option<u16>,
    }

    pub fn write_vpk(path: &Path, files: &[(&str, &[u8])]) {
        let files: Vec<_> = files.iter().map(|&(path, data)| TestFile { path, data, part: None }).collect();
        write_vpk_set(path, &files);
    }

    /// Entries in a numbered part all start at its first byte, so use one file per part.
    pub fn write_vpk_set(path: &Path, files: &[TestFile]) {
        let mut tree = Vec::new();
        let mut data = Vec::new();
        for file in files {
            let (folder, name) = file.path.rsplit_once('/').unwrap_or((" ", file.path));
            let (stem, extension) = name.rsplit_once('.').unwrap_or((name, " "));
            for text in [extension, folder, stem] {
                tree.extend_from_slice(text.as_bytes());
                tree.push(0);
            }
            let offset = file.part.map_or(data.len() as u32, |_| 0);
            tree.extend_from_slice(&crc32fast::hash(file.data).to_le_bytes());
            tree.extend_from_slice(&0u16.to_le_bytes());
            tree.extend_from_slice(&file.part.unwrap_or(STORED_IN_INDEX).to_le_bytes());
            tree.extend_from_slice(&offset.to_le_bytes());
            tree.extend_from_slice(&(file.data.len() as u32).to_le_bytes());
            tree.extend_from_slice(&ENTRY_TERMINATOR.to_le_bytes());
            tree.extend_from_slice(&[0, 0]);
            if file.part.is_none() {
                data.extend_from_slice(file.data);
            }
        }
        tree.push(0);

        let mut bytes = Vec::new();
        for value in [SIGNATURE, 2, tree.len() as u32, data.len() as u32, 0, 0, 0] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes.extend(tree);
        bytes.extend(data);
        std::fs::write(path, bytes).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::{write_vpk, write_vpk_set, TestFile};
    use super::*;
    use crate::steam::fixture::WORKSHOP_ID;

    #[test]
    fn reads_files_and_the_recipe() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("test.vpk");
        write_vpk(
            &path,
            &[
                (RECIPE_PATH, br#"{"tweaks":{"a":1}}"#),
                ("Models/Thing.vmdl_c", b"hello"),
                ("readme", b"no extension"),
            ],
        );

        verify(&path).unwrap();
        let directory = Directory::read(&path).unwrap();
        let paths: Vec<_> = directory.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, [RECIPE_PATH, "models/thing.vmdl_c", "readme"]);
        assert_eq!(directory.read_entry(&directory.entries[1]).unwrap(), b"hello");
        assert_eq!(read_recipe(&path).unwrap().unwrap()["tweaks"]["a"], 1);
    }

    #[test]
    fn a_pack_without_a_recipe_is_not_an_error() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("official.vpk");
        write_vpk(&path, &[("models/x.vmdl_c", b"x")]);
        assert!(read_recipe(&path).unwrap().is_none());
    }

    #[test]
    fn refuses_other_files_and_cut_off_packs() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("test.vpk");
        std::fs::write(&path, b"not a vpk at all").unwrap();
        assert!(verify(&path).is_err());

        write_vpk(&path, &[("a/b.txt", b"12345")]);
        let whole = std::fs::read(&path).unwrap();
        for length in 0..whole.len() {
            std::fs::write(&path, &whole[..length]).unwrap();
            assert!(verify(&path).is_err(), "cut to {length} bytes");
        }
    }

    #[test]
    fn notices_one_changed_byte() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("test.vpk");
        write_vpk(&path, &[("a/b.txt", b"12345")]);
        let mut bytes = std::fs::read(&path).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        std::fs::write(&path, bytes).unwrap();
        assert!(verify(&path).unwrap_err().to_string().contains("damaged"));
    }

    #[test]
    fn a_set_needs_every_part() {
        let temp = tempfile::tempdir().unwrap();
        let part_number = 2;
        let data = b"12345";
        let index = temp.path().join(index_name(WORKSHOP_ID));
        let part = temp.path().join(part_name(WORKSHOP_ID, part_number));
        let file = TestFile { path: "a/b.txt", data, part: Some(part_number) };
        write_vpk_set(&index, &[file]);

        assert_eq!(Directory::read(&index).unwrap().part_paths(), std::slice::from_ref(&part));
        assert!(verify(&index).is_err());
        std::fs::write(&part, data).unwrap();
        verify(&index).unwrap();
    }
}
