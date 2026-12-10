//! Backpack model: parsing SO-cache objects, position maths, integrity checks.

use crate::proto::{CSOEconGameAccountClient, CSOEconItem, CMsgSOMultipleObjects, CMsgSOCacheSubscribed};
use prost::Message;
use std::collections::BTreeMap;

pub const SLOTS_PER_PAGE: u32 = 50;
pub const ROWS: u32 = 5;
pub const COLS: u32 = 10;

/// `inventory` token layout: bit 30 = the GC's "new item" marker, low 16 bits = position
/// (1-based). The new bit does not move the item: it keeps its real position, the UI just
/// draws a NEW strip for it.
pub fn token_to_position(inventory: u32) -> u32 {
    inventory & 0xffff
}

/// The GC's "new item" marker from an `inventory` token (bit 30).
pub fn token_is_new(inventory: u32) -> bool {
    (inventory >> 30) & 1 == 1
}

pub fn position_to_token(position: u32) -> u32 {
    0x8000_0000 | (position & 0xffff)
}

pub fn position_of(page: u32, slot: u32) -> u32 {
    (page.saturating_sub(1)) * SLOTS_PER_PAGE + slot
}

pub fn coords_of(position: u32) -> (u32, u32) {
    if position == 0 {
        return (0, 0);
    }
    let page = (position - 1) / SLOTS_PER_PAGE + 1;
    let slot = (position - 1) % SLOTS_PER_PAGE + 1;
    (page, slot)
}

/// Decode a GC attribute value. TF2 stores floats as 4 bytes, but bools arrive as
/// 1 byte and some numeric attributes as 8 bytes — dropping anything that is not
/// exactly 4 bytes silently lost `cannot trade` (why untradable items showed as
/// tradable) and every other flag-shaped attribute.
pub fn decode_attr_value(bytes: &[u8]) -> Option<u32> {
    match bytes.len() {
        1 => Some(bytes[0] as u32),
        2 => Some(u16::from_le_bytes([bytes[0], bytes[1]]) as u32),
        4 => Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])),
        8 => {
            let raw = u64::from_le_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ]);
            let as_float = f64::from_bits(raw);
            if as_float.is_finite() && as_float >= 0.0 && as_float < u32::MAX as f64 {
                Some(as_float.round() as u32)
            } else {
                Some((raw & 0xffff_ffff) as u32)
            }
        }
        _ => None,
    }
}

#[derive(Clone, Debug)]
pub struct Item {
    pub id: u64,
    pub position: u32,
    pub inventory: u32,
    pub def_index: u32,
    pub quality: u32,
    pub level: u32,
    pub quantity: u32,
    pub flags: u32,
    pub origin: u32,
    pub in_use: bool,
    pub style: u32,
    pub custom_name: String,
    /// a description tag's text, printed in quotes like the game does
    pub custom_desc: String,
    /// (def_index, raw u32) for each attribute with a 4-byte value
    pub attributes: Vec<(u32, u32)>,
    /// (class, slot) pairs this item is equipped on, from `CSOEconItem.equipped_state`
    pub equipped: Vec<(u32, u32)>,
    /// the GC's "new item" bit (inventory token bit 30)
    pub is_new: bool,
}

impl Item {
    pub fn from_proto(p: CSOEconItem) -> Self {
        let attributes = p
            .attribute
            .iter()
            .filter_map(|a| {
                decode_attr_value(&a.value_bytes)
                    .or(Some(a.value))
                    .map(|v| (a.def_index, v))
            })
            .collect();
        Item {
            position: token_to_position(p.inventory),
            id: p.id,
            inventory: p.inventory,
            def_index: p.def_index,
            quality: p.quality,
            level: p.level,
            quantity: p.quantity,
            flags: p.flags,
            origin: p.origin,
            in_use: p.in_use,
            style: p.style,
            custom_name: p.custom_name,
            custom_desc: p.custom_desc,
            attributes,
            equipped: p
                .equipped_state
                .iter()
                .map(|e| (e.new_class, e.new_slot))
                .collect(),
            is_new: token_is_new(p.inventory),
        }
    }

    pub fn label(&self) -> String {
        if !self.custom_name.is_empty() {
            format!("\"{}\"", self.custom_name)
        } else {
            format!("#{}", self.def_index)
        }
    }
}

#[derive(Clone, Default, Debug)]
pub struct Inventory {
    pub steam_id: u64,
    pub slots: u32,
    pub version: u64,
    pub items: Vec<Item>,
}

impl Inventory {
    pub fn pages(&self) -> u32 {
        std::cmp::max(1, (self.slots + SLOTS_PER_PAGE - 1) / SLOTS_PER_PAGE)
    }

    pub fn find(&self, id: u64) -> Option<&Item> {
        self.items.iter().find(|i| i.id == id)
    }

    pub fn find_mut(&mut self, id: u64) -> Option<&mut Item> {
        self.items.iter_mut().find(|i| i.id == id)
    }

    pub fn by_position(&self) -> BTreeMap<u32, &Item> {
        let mut map = BTreeMap::new();
        for item in &self.items {
            if item.position > 0 {
                map.entry(item.position).or_insert(item);
            }
        }
        map
    }

    pub fn conflicts(&self) -> Vec<u32> {
        let mut counts: BTreeMap<u32, u32> = BTreeMap::new();
        for item in &self.items {
            if item.position > 0 {
                *counts.entry(item.position).or_insert(0) += 1;
            }
        }
        counts.into_iter().filter(|(_, n)| *n > 1).map(|(p, _)| p).collect()
    }

    pub fn unplaced(&self) -> Vec<&Item> {
        self.items.iter().filter(|i| i.position == 0).collect()
    }

    pub fn free_slots(&self) -> Vec<u32> {
        let used: std::collections::BTreeSet<u32> =
            self.items.iter().map(|i| i.position).filter(|p| *p > 0).collect();
        (1..=self.slots).filter(|p| !used.contains(p)).collect()
    }

    pub fn add_or_replace(&mut self, item: Item) {
        if let Some(existing) = self.find_mut(item.id) {
            *existing = item;
        } else {
            self.items.push(item);
        }
    }

    pub fn remove(&mut self, id: u64) {
        self.items.retain(|i| i.id != id);
    }

    /// Load a full `CMsgSOCacheSubscribed`.
    pub fn load_subscribed(&mut self, payload: &[u8]) -> anyhow::Result<()> {
        let cache = CMsgSOCacheSubscribed::decode(payload)?;
        if cache.owner != 0 {
            self.steam_id = cache.owner;
        }
        self.version = cache.version;
        self.items.clear();
        let mut found_account = false;
        for group in &cache.objects {
            match group.type_id {
                1 => {
                    for raw in &group.object_data {
                        match CSOEconItem::decode(raw.as_slice()) {
                            Ok(p) if p.id != 0 => self.items.push(Item::from_proto(p)),
                            Ok(_) => eprintln!("[gc] ignoring item with id 0 in cache"),
                            Err(e) => eprintln!("[gc] bad CSOEconItem: {e}"),
                        }
                    }
                }
                7 => {
                    if let Some(raw) = group.object_data.first() {
                        if let Ok(acc) = CSOEconGameAccountClient::decode(raw.as_slice()) {
                            self.slots = if acc.trial_account { 50 } else { 300 }
                                + acc.additional_backpack_slots;
                            found_account = true;
                        }
                    }
                }
                _ => {}
            }
        }
        if !found_account && self.slots == 0 {
            eprintln!("[gc] cache has no account object; assuming a 300-slot backpack");
            self.slots = 300;
        }
        Ok(())
    }

    /// Apply a `CMsgSOMultipleObjects` update.
    pub fn apply_multiple(&mut self, payload: &[u8]) -> anyhow::Result<usize> {
        let update = CMsgSOMultipleObjects::decode(payload)?;
        self.version = update.version;
        let mut applied = 0;
        for obj in &update.objects {
            if self.apply_object(obj.type_id, &obj.object_data) {
                applied += 1;
            }
        }
        Ok(applied)
    }

    pub fn apply_object(&mut self, type_id: i32, data: &[u8]) -> bool {
        match type_id {
            1 => match CSOEconItem::decode(data) {
                Ok(p) if p.id != 0 => {
                    self.add_or_replace(Item::from_proto(p));
                    true
                }
                Ok(_) => {
                    eprintln!("[gc] ignoring SO update for item with id 0");
                    false
                }
                Err(e) => {
                    eprintln!("[gc] bad CSOEconItem update: {e}");
                    false
                }
            },
            7 => match CSOEconGameAccountClient::decode(data) {
                Ok(acc) => {
                    self.slots = if acc.trial_account { 50 } else { 300 } + acc.additional_backpack_slots;
                    true
                }
                Err(_) => false,
            },
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{CSOEconItem, CSOEconItemEquipped};

    /// Bit 30 marks a new item but must not hide its real position: the UI strip keys
    /// off `is_new`, the backpack slot off `position`.
    #[test]
    fn new_bit_keeps_the_real_position() {
        let token = position_to_token(42) | 0x4000_0000;
        assert_eq!(token_to_position(token), 42);
        assert!(token_is_new(token));
        assert!(!token_is_new(position_to_token(42)));
        assert_eq!(token_to_position(0x8000_0000), 0, "unplaced stays 0");
    }

    #[test]
    fn from_proto_keeps_equipped_state() {
        let item = Item::from_proto(CSOEconItem {
            id: 7,
            inventory: 9 | 0x4000_0000,
            equipped_state: vec![
                CSOEconItemEquipped { new_class: 1, new_slot: 0 },
                CSOEconItemEquipped { new_class: 2, new_slot: 1 },
            ],
            ..Default::default()
        });
        assert_eq!(item.position, 9);
        assert!(item.is_new);
        assert_eq!(item.equipped, vec![(1, 0), (2, 1)]);
    }
}

/// Render one page as a 5x10 grid of `position | label`.
pub fn render_page(inv: &Inventory, page: u32) -> String {
    let by_pos = inv.by_position();
    let mut out = String::new();
    out.push_str(&format!(
        "--- page {page} (positions {}-{}) ---\n",
        position_of(page, 1),
        position_of(page, SLOTS_PER_PAGE)
    ));
    for row in 0..ROWS {
        let mut cells = Vec::new();
        for col in 0..COLS {
            let slot = row * COLS + col + 1;
            let pos = position_of(page, slot);
            match by_pos.get(&pos) {
                Some(item) => cells.push(format!("{pos:>3} {:<16}", item.label())),
                None => cells.push(format!("{pos:>3} {:<16}", ".")),
            }
        }
        out.push_str(&cells.join("|"));
        out.push('\n');
    }
    out
}
