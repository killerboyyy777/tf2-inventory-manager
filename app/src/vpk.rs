//! Minimal VPK reader for reading TF2 backpack icon textures straight out of the
//! game's own archives (`tf2_textures_*.vpk`).
//!
//! Format (VPK v2):
//!   0x00 u32 signature 0x55AA1234
//!   0x04 u32 version
//!   0x08 u32 treeSize
//!   ...
//!   0x1C tree
//! Tree walk: three nested NUL-terminated string lists (extension, directory, name),
//! then a 16-byte entry record, then a 2-byte 0xFFFF terminator plus preload bytes.

use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub struct Vpk {
    dir_path: PathBuf,
    /// lowercased "materials/backpack/.../x.vtf" -> (archive index, offset, length)
    entries: HashMap<String, (u16, u32, u32)>,
}

fn cstr(data: &[u8], pos: usize) -> (String, usize) {
    if pos >= data.len() {
        return (String::new(), data.len());
    }
    match data[pos..].iter().position(|b| *b == 0) {
        Some(len) => (
            String::from_utf8_lossy(&data[pos..pos + len]).into_owned(),
            pos + len + 1,
        ),
        None => (String::new(), data.len()),
    }
}

impl Vpk {
    pub fn open(dir_vpk: &Path) -> Result<Self> {
        let data = std::fs::read(dir_vpk)
            .with_context(|| format!("reading {}", dir_vpk.display()))?;
        if data.len() < 12 {
            bail!("{} is too small to be a VPK", dir_vpk.display());
        }
        let magic = u32::from_le_bytes(data[0..4].try_into().unwrap());
        if magic != 0x55AA_1234 {
            bail!("bad VPK signature {magic:#x}");
        }
        let version = u32::from_le_bytes(data[4..8].try_into().unwrap());
        let tree_size = u32::from_le_bytes(data[8..12].try_into().unwrap()) as usize;
        let mut p = if version == 2 { 28 } else { 12 };
        let end = (p + tree_size).min(data.len());

        let mut entries: HashMap<String, (u16, u32, u32)> = HashMap::new();

        while p < end {
            let (ext, np) = cstr(&data, p);
            p = np;
            if ext.is_empty() {
                break;
            }
            loop {
                let (dir, np) = cstr(&data, p);
                p = np;
                if dir.is_empty() {
                    break;
                }
                loop {
                    let (name, np) = cstr(&data, p);
                    p = np;
                    if name.is_empty() {
                        break;
                    }
                    if p + 18 > data.len() {
                        return Ok(Vpk { dir_path: dir_vpk.to_path_buf(), entries });
                    }
                    let _crc = u32::from_le_bytes(data[p..p + 4].try_into().unwrap());
                    let preload = u16::from_le_bytes(data[p + 4..p + 6].try_into().unwrap()) as usize;
                    let arch = u16::from_le_bytes(data[p + 6..p + 8].try_into().unwrap());
                    let off = u32::from_le_bytes(data[p + 8..p + 12].try_into().unwrap());
                    let len = u32::from_le_bytes(data[p + 12..p + 16].try_into().unwrap());
                    p += 16;
                    if p + 2 > data.len() {
                        break;
                    }
                    let term = u16::from_le_bytes(data[p..p + 2].try_into().unwrap());
                    p += 2;
                    if term != 0xFFFF {
                        // desynced; stop rather than read garbage
                        break;
                    }
                    p += preload;
                    let key = format!("{dir}/{name}.{ext}").to_lowercase();
                    entries.insert(key, (arch, off, len));
                }
            }
        }

        Ok(Vpk { dir_path: dir_vpk.to_path_buf(), entries })
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Every path in the archive, for diagnostics like `vpkfind`.
    pub fn entries(&self) -> impl Iterator<Item = &String> {
        self.entries.keys()
    }

    pub fn contains(&self, path: &str) -> bool {
        self.entries.contains_key(&path.to_ascii_lowercase())
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Read a file by its in-archive path (case-insensitive).
    pub fn read(&self, path: &str) -> Result<Vec<u8>> {
        let key = path.to_lowercase().replace('\\', "/");
        let (arch, off, len) = *self
            .entries
            .get(&key)
            .ok_or_else(|| anyhow::anyhow!("{path} not in {}", self.dir_path.display()))?;

        let stem = self
            .dir_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .trim_end_matches("_dir");
        let mut data = Vec::with_capacity(len as usize);

        if arch == 0xFFFF {
            // data lives inside the dir vpk
            let mut f = File::open(&self.dir_path)?;
            f.seek(SeekFrom::Start(off as u64))?;
            data.resize(len as usize, 0);
            f.read_exact(&mut data)?;
        } else {
            let chunk = self
                .dir_path
                .with_file_name(format!("{stem}_{arch:03}.vpk"));
            let mut f = File::open(&chunk)
                .with_context(|| format!("opening {}", chunk.display()))?;
            f.seek(SeekFrom::Start(off as u64))?;
            data.resize(len as usize, 0);
            f.read_exact(&mut data)?;
        }
        Ok(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cstr_reads_nul_terminated() {
        let buf = b"vtf\0materials\0";
        assert_eq!(cstr(buf, 0).0, "vtf");
        assert_eq!(cstr(buf, 4).0, "materials");
    }
}
