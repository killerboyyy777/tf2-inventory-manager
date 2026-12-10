//! Layout backups.
//!
//! Plain text on purpose: no serde, trivially readable, and it stores item IDs +
//! positions only (never names), so a restore can verify the items still exist.

use crate::inventory::Inventory;
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAGIC: &str = "# tf2-sorter backup v1";

#[derive(Debug, Clone)]
pub struct Backup {
    pub steam_id: u64,
    pub slots: u32,
    pub taken_unix: u64,
    /// (item_id, position)
    pub entries: Vec<(u64, u32)>,
}

impl Backup {
    pub fn from_inventory(inv: &Inventory) -> Self {
        let mut entries: Vec<(u64, u32)> = inv
            .items
            .iter()
            .filter(|i| i.position > 0)
            .map(|i| (i.id, i.position))
            .collect();
        entries.sort_by_key(|(_, pos)| *pos);
        let taken_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        Backup {
            steam_id: inv.steam_id,
            slots: inv.slots,
            taken_unix,
            entries,
        }
    }

    pub fn to_text(&self) -> String {
        let mut out = String::new();
        out.push_str(MAGIC);
        out.push('\n');
        out.push_str(&format!("# steamid {}\n", self.steam_id));
        out.push_str(&format!("# slots {}\n", self.slots));
        out.push_str(&format!("# taken {}\n", self.taken_unix));
        for (id, pos) in &self.entries {
            out.push_str(&format!("{id} {pos}\n"));
        }
        out
    }

    pub fn parse(text: &str) -> Result<Self> {
        let mut steam_id = 0u64;
        let mut slots = 0u32;
        let mut taken_unix = 0u64;
        let mut entries = Vec::new();
        let mut saw_magic = false;

        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Some(rest) = line.strip_prefix('#') {
                let rest = rest.trim();
                if rest.starts_with("tf2-sorter backup") {
                    saw_magic = true;
                } else if let Some(v) = rest.strip_prefix("steamid ") {
                    steam_id = v.trim().parse().unwrap_or(0);
                } else if let Some(v) = rest.strip_prefix("slots ") {
                    slots = v.trim().parse().unwrap_or(0);
                } else if let Some(v) = rest.strip_prefix("taken ") {
                    taken_unix = v.trim().parse().unwrap_or(0);
                }
                continue;
            }
            let mut parts = line.split_whitespace();
            let id: u64 = parts.next().and_then(|s| s.parse().ok()).context("bad item id")?;
            let pos: u32 = parts.next().and_then(|s| s.parse().ok()).context("bad position")?;
            entries.push((id, pos));
        }

        if !saw_magic {
            bail!("not a tf2-sorter backup (missing header)");
        }
        Ok(Backup { steam_id, slots, taken_unix, entries })
    }

    /// Position map for the planner, restricted to items that still exist.
    pub fn desired_map(&self, inv: &Inventory) -> (std::collections::BTreeMap<u32, u64>, usize) {
        let mut map = std::collections::BTreeMap::new();
        let mut missing = 0;
        for (id, pos) in &self.entries {
            if inv.find(*id).is_some() {
                map.insert(*pos, *id);
            } else {
                missing += 1;
            }
        }
        (map, missing)
    }
}

pub fn save(dir: &Path, inv: &Inventory) -> Result<PathBuf> {
    std::fs::create_dir_all(dir).ok();
    let backup = Backup::from_inventory(inv);
    let mut name = format!("layout-{}.txt", backup.taken_unix);
    let mut path = dir.join(&name);
    // Two applies in the same second must not overwrite the earlier backup.
    for suffix in 1..1000 {
        if !path.exists() {
            break;
        }
        name = format!("layout-{}-{suffix}.txt", backup.taken_unix);
        path = dir.join(&name);
    }
    std::fs::write(&path, backup.to_text())
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

pub fn load(path: &Path) -> Result<Backup> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading {}", path.display()))?;
    Backup::parse(&text)
}

/// Newest backup in `dir`, by file name (timestamps sort lexically).
pub fn latest(dir: &Path) -> Result<PathBuf> {
    let mut best: Option<PathBuf> = None;
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) != Some("txt") {
            continue;
        }
        if best.as_ref().map(|b| path > *b).unwrap_or(true) {
            best = Some(path);
        }
    }
    best.ok_or_else(|| anyhow::anyhow!("no backups in {}", dir.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inventory::{Inventory, Item};

    fn item(id: u64, position: u32) -> Item {
        Item {
            equipped: Vec::new(),
            is_new: false,
            id,
            position,
            inventory: 0,
            def_index: 1,
            quality: 6,
            level: 1,
            quantity: 1,
            flags: 0,
            origin: 0,
            in_use: false,
            style: 0,
            custom_name: String::new(),
            custom_desc: String::new(),
            attributes: Vec::new(),
        }
    }

    fn inv() -> Inventory {
        Inventory {
            steam_id: 76561190000000000,
            slots: 600,
            version: 1,
            items: vec![item(10, 1), item(20, 2), item(30, 0)],
        }
    }

    #[test]
    fn round_trips() {
        let b = Backup::from_inventory(&inv());
        assert_eq!(b.entries.len(), 2, "unplaced items are not recorded");
        let parsed = Backup::parse(&b.to_text()).unwrap();
        assert_eq!(parsed.steam_id, b.steam_id);
        assert_eq!(parsed.slots, 600);
        assert_eq!(parsed.entries, b.entries);
    }

    #[test]
    fn rejects_foreign_files() {
        assert!(Backup::parse("10 1\n").is_err());
    }

    #[test]
    fn desired_map_skips_items_that_are_gone() {
        let b = Backup::from_inventory(&inv());
        let mut now = inv();
        now.items.retain(|i| i.id != 20); // 20 was sold
        let (map, missing) = b.desired_map(&now);
        assert_eq!(missing, 1);
        assert_eq!(map.len(), 1);
        assert_eq!(map[&1], 10);
    }
}
