//! Remembering the planned bag between runs.
//!
//! The planned layout is a local edit that never touches Steam until Apply, so losing it
//! on every launch means redoing the arrangement by hand. This saves it to
//! `cache/planned.json` and restores it when the same items are still in the bag.
//!
//! Restore is deliberately conservative: a saved slot is only reused when its item still
//! exists in the plan that just arrived. Anything unknown (an item traded away, a slot
//! number past the end of the bag) is dropped rather than guessed at.

use crate::editor::Editor;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const DEFAULT_PATH: &str = "cache/planned.json";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Saved {
    pub slots: u32,
    /// serialised as pairs because JSON object keys cannot be integers
    pub layout: Vec<(u32, u64)>,
    /// In empty-plan mode the partial layout is intentional, not missing data.
    #[serde(default)]
    pub empty_plan: bool,
}

impl Saved {
    pub fn from_editor(e: &Editor) -> Self {
        Self {
            slots: e.slots,
            layout: e.layout.iter().map(|(s, id)| (*s, *id)).collect(),
            empty_plan: e.empty_plan,
        }
    }

    pub fn to_map(&self) -> BTreeMap<u32, u64> {
        self.layout.iter().copied().collect()
    }
}

pub fn path() -> PathBuf {
    PathBuf::from(DEFAULT_PATH)
}

pub fn save(path: &Path, e: &Editor) -> std::io::Result<()> {
    let saved = Saved::from_editor(e);
    let json = serde_json::to_string(&saved).map_err(std::io::Error::other)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // atomic: a kill mid-write must not leave a half file that fails to load next time
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, path)
}

pub fn load(path: &Path) -> Option<Saved> {
    let text = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str::<Saved>(&text) {
        Ok(saved) => Some(saved),
        Err(err) => {
            eprintln!("[planned] ignoring unreadable {}: {err}", path.display());
            let _ = std::fs::remove_file(path);
            None
        }
    }
}

pub fn clear(path: &Path) {
    let _ = std::fs::remove_file(path);
}

/// Put a saved layout back onto `editor`, keeping only items that still exist.
///
/// Returns how many slots were restored, or `None` when the save does not fit this bag
/// at all (different slot count, or nothing recognisable).
pub fn apply(editor: &mut Editor, saved: &Saved) -> Option<usize> {
    if saved.slots != editor.slots {
        return None;
    }
    let mut restored = BTreeMap::new();
    for (slot, id) in saved.to_map() {
        if slot == 0 || slot > editor.slots {
            continue;
        }
        if editor.items.contains_key(&id) {
            restored.insert(slot, id);
        }
    }
    // Every item that HAS a backpack slot must be accounted for. Items at position 0
    // are unplaced and deliberately absent from the layout; counting them here used to
    // reject every saved layout for accounts with newly granted items.
    if !saved.empty_plan && restored.len() != editor.current.len() {
        return None;
    }
    let n = restored.len();
    editor.layout = restored;
    editor.empty_plan = saved.empty_plan;
    Some(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::ItemView;
    use crate::rules::Kind;
    use std::collections::HashMap;

    fn item(id: u64) -> ItemView {
        ItemView {
            equipped: Vec::new(),
            is_new: false,
            paintkit: None,
            decal: None,
            pos: 0,
            id,
            defindex: 200,
            name: "Scattergun".into(),
            weapon: String::new(),
            quality: 6,
            level: 1,
            slot: "primary".into(),
            class: "scout".into(),
            kind: Kind::Weapon,
            halloween: false,
            craftable: Some(true),
            paintable: false,
            tradable: Some(true),
            uses: 0,
            marketable: Some(true),
            info: Vec::new(),
            icon: String::new(),
            icon_url: String::new(),
            icon_url_alt: String::new(),
            desc: String::new(),
            grade: None,
            strange_rank: None,
            wear: String::new(),
        }
    }

    fn editor(ids: &[u64]) -> Editor {
        let mut layout = BTreeMap::new();
        let mut items = HashMap::new();
        for (i, id) in ids.iter().enumerate() {
            layout.insert(i as u32 + 1, *id);
            items.insert(*id, item(*id));
        }
        Editor {
            slots: 300,
            current: layout.clone(),
            layout,
            items,
            selection: Default::default(),
            anchor: None,
            dragging: None,
            empty_plan: false,
            drag_from_plan: false,
            remember_layout: true,
            overflow: crate::settings::MoveOverflow::StayOnPage,
            history: Vec::new(),
            future: Vec::new(),
        }
    }

    #[test]
    fn round_trips_through_a_file() {
        let dir = std::env::temp_dir().join("tf2sorter-planned-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("planned.json");

        let mut e = editor(&[10, 20, 30]);
        e.layout.insert(1, 30);
        e.layout.insert(2, 10);
        e.layout.insert(3, 20);
        save(&path, &e).unwrap();

        let saved = load(&path).expect("file must load");
        let mut target = editor(&[10, 20, 30]);
        assert_eq!(apply(&mut target, &saved), Some(3));
        assert_eq!(target.layout.get(&1), Some(&30));
        assert_eq!(target.layout.get(&2), Some(&10));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restores_layout_when_the_bag_has_unplaced_items() {
        let mut target = editor(&[10, 20]);
        let mut fresh_item = item(30);
        fresh_item.pos = 0; // newly granted, no slot yet
        target.items.insert(30, fresh_item);
        let saved = Saved {
            slots: 300,
            layout: vec![(1, 20), (2, 10)],
            empty_plan: false,
        };
        assert_eq!(apply(&mut target, &saved), Some(2));
        assert_eq!(target.layout.get(&1), Some(&20));
        assert!(target.items.contains_key(&30)); // still displayed
    }

    #[test]
    fn refuses_a_layout_with_items_that_are_gone() {
        let saved = Saved {
            slots: 300,
            layout: vec![(1, 10), (2, 99)], // 99 is not in the bag any more
            empty_plan: false,
        };
        let mut e = editor(&[10, 20]);
        assert_eq!(apply(&mut e, &saved), None, "must not drop the missing item's neighbour");
        // and the editor is untouched
        assert_eq!(e.layout.get(&1), Some(&10));
        assert_eq!(e.layout.len(), 2);
    }

    #[test]
    fn ignores_a_save_from_a_different_bag_size() {
        let saved = Saved { slots: 600, layout: vec![(1, 10)], empty_plan: false };
        let mut e = editor(&[10]);
        assert_eq!(apply(&mut e, &saved), None);
    }

    #[test]
    fn corrupt_file_is_dropped() {
        let dir = std::env::temp_dir().join("tf2sorter-planned-corrupt");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("planned.json");
        std::fs::write(&path, "{\"slots\": 300, \"layout\": [[1, 10]]").unwrap();
        assert!(load(&path).is_none());
        assert!(!path.exists(), "a corrupt save is removed, not retried forever");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
