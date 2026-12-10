//! GC session on top of the local bridge: welcome, SO cache, moves, refresh.

use crate::gc::{Bridge, GcMessage, PROTO_MASK};
use crate::inventory::{position_to_token, Inventory, Item};
use crate::planner::Move;
use crate::proto::*;
use anyhow::{bail, Result};
use prost::Message;
use std::time::{Duration, Instant};

pub const EGC_SET_ITEM_POSITION: u32 = 1001;
pub const EGC_SET_ITEM_POSITIONS: u32 = 1100;
pub const EGC_CLIENT_WELCOME: u32 = 4004;
pub const EGC_CLIENT_GOODBYE: u32 = 4008;
pub const EGC_UPDATE_ITEM_SCHEMA: u32 = 1049;
pub const EGC_SORT_ITEMS: u32 = 1041;

pub const ESO_CREATE: u32 = 21;
pub const ESO_UPDATE: u32 = 22;
pub const ESO_DESTROY: u32 = 23;
pub const ESO_CACHE_SUBSCRIBED: u32 = 24;
pub const ESO_UPDATE_MULTIPLE: u32 = 26;
pub const ESO_CACHE_SUBSCRIPTION_CHECK: u32 = 27;
pub const ESO_CACHE_SUBSCRIPTION_REFRESH: u32 = 28;

pub struct Session {
    pub bridge: Bridge,
    pub inv: Inventory,
    pub version: u32,
    pub schema_url: Option<String>,
    pub saw_cache: bool,
    /// Recent GC messages, newest last. Item actions are confirmed by their response
    /// message and then by a fresh cache refresh; this ring is how the action layer
    /// sees responses without needing to own the GC pipe.
    pub recent: Vec<(u32, Vec<u8>)>,
    /// While refreshing, ignore CacheSubscribed messages with a version we already saw.
    refresh_after_version: Option<u64>,
}

impl Session {
    /// Attach to the running Steam client and wait for the GC to welcome us.
    ///
    /// The GC rate-limits logons when a client reconnects quickly, so keep asking
    /// for a couple of minutes instead of failing on the first 20s.
    pub fn open(dll: &str) -> Result<Self> {
        let bridge = Bridge::attach(dll, 440)?;
        eprintln!("[gc] transport: {}", bridge.transport);
        let mut session = Session {
            bridge,
            inv: Inventory::default(),
            version: 0,
            schema_url: None,
            saw_cache: false,
            recent: Vec::new(),
            refresh_after_version: None,
        };
        let deadline = Instant::now() + Duration::from_secs(180);
        loop {
            match session.wait_for_welcome(Duration::from_secs(20)) {
                Ok(()) => return Ok(session),
                Err(e) if Instant::now() < deadline => {
                    eprintln!("[gc] no welcome yet ({e}) — retrying");
                    std::thread::sleep(Duration::from_secs(6));
                }
                Err(e) => {
                    anyhow::bail!(
                        "the GC never welcomed us ({e}). Check Steam is running and logged in, \
                         and that Team Fortress 2 is closed"
                    )
                }
            }
        }
    }

    fn next_message(&self, deadline: Instant) -> Result<GcMessage> {
        let now = Instant::now();
        if now >= deadline {
            bail!("timed out waiting for GC message");
        }
        self.bridge
            .pump_for(deadline - now)
            .ok_or_else(|| anyhow::anyhow!("timed out waiting for GC message"))
    }

    fn wait_for_welcome(&mut self, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            let msg = self.next_message(deadline)?;
            let is_welcome = msg.type_id == EGC_CLIENT_WELCOME;
            self.handle(msg)?;
            if is_welcome {
                return Ok(());
            }
        }
    }

    /// Pull the whole backpack, waiting for a fresh CacheSubscribed.
    /// Re-asks the GC if nothing arrives — a lost refresh request is common enough
    /// that a single ask is not reliable.
    pub fn load_backpack(&mut self, timeout: Duration) -> Result<()> {
        if self.saw_cache {
            return Ok(());
        }
        self.pump_until_cache(timeout)
    }

    fn pump_until_cache(&mut self, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        let mut next_nudge = Instant::now() + Duration::from_secs(6);
        loop {
            if Instant::now() >= deadline {
                bail!("timed out waiting for the SO cache from the GC");
            }
            if Instant::now() >= next_nudge {
                let _ = self.request_refresh();
                next_nudge = Instant::now() + Duration::from_secs(6);
            }
            if let Some(msg) = self.bridge.pump_for(Duration::from_millis(200)) {
                self.handle(msg)?;
                if self.saw_cache {
                    return Ok(());
                }
            }
        }
    }

    /// Apply one GC message to local state.
    fn handle(&mut self, msg: GcMessage) -> Result<()> {
        if std::env::var_os("TF2SORTER_DEBUG").is_some() {
            eprintln!(
                "[gc] <- type {} ({} bytes, protobuf {})",
                msg.type_id,
                msg.payload.len(),
                msg.protobuf
            );
        }
        self.recent.push((msg.type_id, msg.payload.clone()));
        if self.recent.len() > 64 {
            self.recent.remove(0);
        }
        match msg.type_id {
            EGC_CLIENT_WELCOME => {
                let welcome = CMsgClientWelcome::decode(msg.payload.as_slice())?;
                self.version = welcome.version;
                Ok(())
            }
            EGC_CLIENT_GOODBYE => bail!("GC closed the session"),
            EGC_UPDATE_ITEM_SCHEMA => {
                if let Ok(schema) = CMsgUpdateItemSchema::decode(msg.payload.as_slice()) {
                    self.schema_url = Some(schema.items_game_url);
                }
                Ok(())
            }
            ESO_CACHE_SUBSCRIPTION_CHECK => {
                let check = CMsgSOCacheSubscriptionCheck::decode(msg.payload.as_slice())?;
                if self.inv.steam_id == 0 && check.owner != 0 {
                    self.inv.steam_id = check.owner;
                }
                self.request_refresh()?;
                Ok(())
            }
            ESO_CACHE_SUBSCRIBED => {
                // A cache that was already queued before we asked for a refresh is not
                // evidence of anything. Only accept a strictly newer version.
                if let Some(min_version) = self.refresh_after_version {
                    let incoming = CMsgSOCacheSubscribed::decode(msg.payload.as_slice())
                        .map(|c| c.version)
                        .unwrap_or(0);
                    if incoming <= min_version {
                        return Ok(());
                    }
                    self.refresh_after_version = None;
                }
                self.inv.load_subscribed(&msg.payload)?;
                self.saw_cache = true;
                Ok(())
            }
            ESO_UPDATE_MULTIPLE => {
                self.inv.apply_multiple(&msg.payload)?;
                Ok(())
            }
            ESO_UPDATE | ESO_CREATE => {
                if let Ok(update) = CMsgSOSingleObject::decode(msg.payload.as_slice()) {
                    self.inv.apply_object(update.type_id, &update.object_data);
                }
                Ok(())
            }
            ESO_DESTROY => {
                // Destroy is NOT an upsert. Decoding an empty object as a default
                // CSOEconItem used to insert a phantom item with id 0.
                if let Ok(update) = CMsgSOSingleObject::decode(msg.payload.as_slice()) {
                    if let Ok(item) = crate::proto::CSOEconItem::decode(update.object_data.as_slice()) {
                        if item.id != 0 {
                            self.inv.remove(item.id);
                        }
                    }
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    pub fn request_refresh(&self) -> Result<()> {
        if self.inv.steam_id == 0 {
            return Ok(());
        }
        self.bridge.send_proto(
            ESO_CACHE_SUBSCRIPTION_REFRESH,
            &CMsgSOCacheSubscriptionRefresh { owner: self.inv.steam_id },
        )
    }

    /// Items at position 0 (Valve's "unacknowledged" state) paired with the first free
    /// 1-based slots. Kept pure so the placement rule can be tested without a GC.
    pub fn placement_moves(inv: &Inventory) -> Vec<Move> {
        let new_items: Vec<u64> = inv
            .items
            .iter()
            .filter(|i| i.position == 0)
            .map(|i| i.id)
            .collect();
        let free = inv.free_slots();
        new_items
            .into_iter()
            .zip(free)
            .map(|(item, to)| Move { item, to })
            .collect()
    }

    /// Automatically give every new item the first free slot, then refresh and verify.
    /// This is an opt-in deviation from the game client, which waits for an explicit
    /// acknowledgement in its pickup panel.
    pub fn auto_place_new(&mut self) -> Result<Option<String>> {
        let moves = Self::placement_moves(&self.inv);
        if moves.is_empty() {
            return Ok(None);
        }
        let n = moves.len();
        self.move_many(&moves)?;
        self.refresh(Duration::from_secs(25))?;
        let failed: Vec<u64> = moves
            .iter()
            .filter(|m| {
                self.inv
                    .find(m.item)
                    .map_or(true, |item| item.position != m.to)
            })
            .map(|m| m.item)
            .collect();
        let summary = if failed.is_empty() {
            format!("AUTO-PLACED {n} NEW ITEM(S) INTO FREE SLOTS — VERIFIED")
        } else {
            format!(
                "AUTO-PLACED {}/{} NEW ITEM(S); GC did not confirm: {:?}",
                n - failed.len(),
                n,
                failed
            )
        };
        Ok(Some(summary))
    }

    /// Ask for a fresh cache and apply it. This is the only trustworthy verification.
    pub fn refresh(&mut self, timeout: Duration) -> Result<()> {
        self.saw_cache = false;
        self.refresh_after_version = Some(self.inv.version);
        self.request_refresh()?;
        self.pump_until_cache(timeout)
    }

    /// Single position move (k_EMsgGCSetItemPosition, legacy 16-byte body).
    pub fn move_one(&self, item: u64, position: u32) -> Result<()> {
        let token = position_to_token(position);
        let mut body = Vec::with_capacity(16);
        body.extend_from_slice(&item.to_le_bytes());
        body.extend_from_slice(&token.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        self.bridge.send_legacy(EGC_SET_ITEM_POSITION, &body)
    }

    /// Server-side sort (k_EMsgGCSortItems). This is all TF2Autobot does for
    /// inventory ordering — it has no custom positioning at all.
    pub fn sort_backpack(&self, sort_type: u32) -> Result<()> {
        self.bridge.send_proto(EGC_SORT_ITEMS, &CMsgSortItems { sort_type })
    }

    /// Batched position move (k_EMsgGCSetItemPositions, protobuf).
    pub fn move_many(&self, moves: &[Move]) -> Result<()> {
        let req = CMsgSetItemPositions {
            item_positions: moves
                .iter()
                .map(|m| ItemPosition {
                    item_id: m.item,
                    position: position_to_token(m.to),
                })
                .collect(),
        };
        self.bridge.send_proto(EGC_SET_ITEM_POSITIONS, &req)
    }

    pub fn item(&self, id: u64) -> Option<&Item> {
        self.inv.find(id)
    }

    /// Wait for one of the given action-response message IDs. All messages seen on the
    /// way are still applied to the inventory, so a response never hides SO updates.
    pub fn wait_for_response(
        &mut self,
        ids: &[u32],
        timeout: Duration,
    ) -> Option<(u32, Vec<u8>)> {
        if ids.is_empty() {
            return None;
        }
        let deadline = Instant::now() + timeout;
        loop {
            // Check first, every iteration: the caller clears `recent` before sending,
            // so a reply that landed during SendMessage is still a fresh response.
            if let Some(hit) = self
                .recent
                .iter()
                .find(|(t, _)| ids.contains(t))
                .cloned()
            {
                return Some(hit);
            }
            if Instant::now() >= deadline {
                return None;
            }
            match self.bridge.pump_for(Duration::from_millis(100)) {
                Some(msg) => {
                    let type_id = msg.type_id;
                    let payload = msg.payload.clone();
                    let _ = self.handle(msg);
                    if ids.contains(&type_id) {
                        return Some((type_id, payload));
                    }
                }
                None => {}
            }
        }
    }

    /// Drain updates for a while so the local model catches up (best effort).
    pub fn settle(&mut self, quiet: Duration, max: Duration) {
        let start = Instant::now();
        let mut last = Instant::now();
        while start.elapsed() < max {
            match self.bridge.pump_for(Duration::from_millis(50)) {
                Some(msg) => {
                    let _ = self.handle(msg);
                    last = Instant::now();
                }
                None => {
                    if last.elapsed() >= quiet {
                        break;
                    }
                }
            }
        }
    }
}

/// Message types that carry protobuf payloads.
#[allow(dead_code)]
pub fn is_proto_type(type_id: u32) -> bool {
    type_id & PROTO_MASK != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: u64, position: u32) -> crate::inventory::Item {
        crate::inventory::Item {
            equipped: Vec::new(),
            is_new: false,
            id,
            position,
            inventory: if position == 0 { 0 } else { 0x8000_0000 | position },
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

    #[test]
    fn new_items_get_the_first_free_slots() {
        let mut inv = Inventory::default();
        inv.slots = 5;
        inv.items = vec![item(1, 2), item(2, 0), item(3, 0), item(4, 4)];
        let moves = Session::placement_moves(&inv);
        assert_eq!(moves.len(), 2);
        assert_eq!(moves[0], Move { item: 2, to: 1 });
        assert_eq!(moves[1], Move { item: 3, to: 3 });
    }
}
