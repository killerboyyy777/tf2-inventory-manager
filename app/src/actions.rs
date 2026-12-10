//! GC item actions.
//!
//! The backpack editor is deliberately read-only except for positions; this module is the
//! opt-in side that actually consumes items. Everything here goes through the same local
//! Steam GC bridge as the sorter — no credentials, no second GC session, no TF2 process.
//!
//! Wire formats live in `wire.rs`; this file holds the user-facing intent, the suggestions
//! derived from a backpack, and the before/after verification that every action reports.

use crate::inventory::Inventory;
use crate::pipeline::{ItemView, Plan};
use crate::session::Session;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

/// Attributes that the GC lets us strip from an item without consuming a tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RemovableAttribute {
    Paint,
    CustomTexture,
    MakersMark,
    Killstreak,
    GiftedBy,
    Festivizer,
}

impl RemovableAttribute {
    pub const ALL: &'static [Self] = &[
        Self::Paint,
        Self::CustomTexture,
        Self::MakersMark,
        Self::Killstreak,
        Self::GiftedBy,
        Self::Festivizer,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Paint => "paint",
            Self::CustomTexture => "custom texture",
            Self::MakersMark => "Maker's Mark",
            Self::Killstreak => "killstreak",
            Self::GiftedBy => "gifted-by tag",
            Self::Festivizer => "festivizer",
        }
    }

    /// The remove-request message ID (the reply is conventionally id + 1).
    pub fn message_id(self) -> u32 {
        match self {
            Self::Paint => 1031,
            Self::CustomTexture => 1051,
            Self::MakersMark => 1053,
            Self::Killstreak => 1094,
            Self::GiftedBy => 2570,
            Self::Festivizer => 2572,
        }
    }
}

/// One GC action. Item IDs are the 64-bit IDs reported by the SO cache, not defindexes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Action {
    /// Acknowledge a newly granted item by giving it the first free backpack slot —
    /// what the game client does when the player accepts the item-pickup panel.
    Place { item: u64, position: u32 },
    /// Generic consumable use: stuffed stockings, backpack expanders, promo items, etc.
    UseItem { item: u64 },
    /// Unbox a crate/case with a key.
    UnlockCrate { key: u64, item: u64 },
    /// Craft a recipe from item IDs. `recipe: -2` is the GC's "wildcard recipe" sentinel.
    Craft { items: Vec<u64>, recipe: i16 },
    /// Trade-up (crafting recipe upgrade), 10 items into one.
    TradeUp { items: Vec<u64> },
    Delete { item: u64 },
    GiftWrap { wrap: u64, item: u64 },
    DeliverGift { gift: u64, steam_id: u64 },
    UnwrapGift { gift: u64 },
    NameItem {
        nametag: u64,
        item: u64,
        name: String,
        description: bool,
    },
    RemoveName { item: u64 },
    Paint {
        paint: u64,
        item: u64,
        /// 0 = pattern index from the paint can; the GC accepts the explicit index too.
        pattern: u32,
    },
    RemoveAttribute {
        item: u64,
        attribute: RemovableAttribute,
    },
    SetStyle { item: u64, style: u32 },
    ApplyStrangePart { part: u64, item: u64 },
    RemoveStrangePart { item: u64, score_type: u32 },
    ResetStrangeScores { item: u64 },
    StrangeCountTransfer { tool: u64, src: u64, dest: u64 },
    ApplyXifier { xifier: u64, item: u64 },
    ApplyUpgradeCard { card: u64, item: u64 },
    RemoveUpgradeCard { item: u64, attribute_index: u32 },
    ApplyAutograph { autograph: u64, item: u64 },
    ConsumePaintKit { source_id: u64, target_defindex: u32 },
    Sort { sort_type: u32 },
    /// Advanced escape hatch: raw protobuf/legacy payload. Guarded in the UI by a
    /// separate toggle so it can never be reached by a stray click.
    Raw {
        msg_type: u32,
        protobuf: bool,
        hex: String,
    },
}

impl Action {
    /// Every backpack item ID this action names (for confirmation text and lookup).
    pub fn targets(&self) -> Vec<u64> {
        match self {
            Self::Place { item, .. } | Self::UseItem { item }
            | Self::Delete { item }
            | Self::UnwrapGift { gift: item }
            | Self::RemoveName { item }
            | Self::SetStyle { item, .. }
            | Self::Paint { item, .. }
            | Self::RemoveAttribute { item, .. }
            | Self::RemoveStrangePart { item, .. }
            | Self::ResetStrangeScores { item }
            | Self::RemoveUpgradeCard { item, .. } => vec![*item],
            Self::UnlockCrate { key, item } => {
                // key == 0 is the keyless-case sentinel, not an item to name.
                if *key == 0 {
                    vec![*item]
                } else {
                    vec![*key, *item]
                }
            }
            Self::GiftWrap { wrap: key, item }
            | Self::ApplyStrangePart { part: key, item }
            | Self::ApplyXifier { xifier: key, item }
            | Self::ApplyUpgradeCard { card: key, item }
            | Self::ApplyAutograph { autograph: key, item }
            | Self::NameItem {
                nametag: key, item, ..
            } => vec![*key, *item],
            Self::ConsumePaintKit { source_id, .. } => vec![*source_id],
            Self::StrangeCountTransfer { tool, src, dest } => vec![*tool, *src, *dest],
            Self::DeliverGift { gift, .. } => vec![*gift],
            Self::Craft { items, .. } | Self::TradeUp { items } => items.clone(),
            Self::Sort { .. } | Self::Raw { .. } => Vec::new(),
        }
    }

    /// Short verb shown on buttons and in the log.
    pub fn verb(&self) -> &'static str {
        match self {
            Self::Place { .. } => "PLACE IN BAG",
            Self::UseItem { .. } => "USE",
            Self::UnlockCrate { .. } => "UNBOX",
            Self::Craft { .. } => "CRAFT",
            Self::TradeUp { .. } => "TRADE-UP",
            Self::Delete { .. } => "DELETE",
            Self::GiftWrap { .. } => "GIFT WRAP",
            Self::DeliverGift { .. } => "DELIVER GIFT",
            Self::UnwrapGift { .. } => "UNWRAP GIFT",
            Self::NameItem { .. } => "NAME ITEM",
            Self::RemoveName { .. } => "REMOVE NAME",
            Self::Paint { .. } => "PAINT",
            Self::RemoveAttribute { .. } => "REMOVE ATTRIBUTE",
            Self::SetStyle { .. } => "SET STYLE",
            Self::ApplyStrangePart { .. } => "APPLY STRANGE PART",
            Self::RemoveStrangePart { .. } => "REMOVE STRANGE PART",
            Self::ResetStrangeScores { .. } => "RESET STRANGE SCORES",
            Self::StrangeCountTransfer { .. } => "TRANSFER STRANGE COUNT",
            Self::ApplyXifier { .. } => "APPLY XIFIER",
            Self::ApplyUpgradeCard { .. } => "APPLY UPGRADE CARD",
            Self::RemoveUpgradeCard { .. } => "REMOVE UPGRADE CARD",
            Self::ApplyAutograph { .. } => "APPLY AUTOGRAPH",
            Self::ConsumePaintKit { .. } => "APPLY WAR PAINT",
            Self::Sort { .. } => "SORT BACKPACK",
            Self::Raw { .. } => "RAW GC MESSAGE",
        }
    }

    /// Does this action consume an item or otherwise cannot be undone?
    pub fn irreversible(&self) -> bool {
        !matches!(
            self,
            Self::Sort { .. }
                | Self::Place { .. }
                | Self::SetStyle { .. }
                | Self::RemoveName { .. }
                | Self::RemoveAttribute { .. }
                | Self::RemoveStrangePart { .. }
                | Self::ResetStrangeScores { .. }
                | Self::RemoveUpgradeCard { .. }
        )
    }

    /// Should a successful action produce a visible before/after difference in our
    /// inventory model? Sort only reorders positions, and Raw is opaque; everything
    /// else must consume a tool, grant an item or change an item attribute.
    pub fn expects_inventory_change(&self) -> bool {
        !matches!(self, Self::Sort { .. } | Self::Raw { .. })
    }

    /// The exact consequence shown in the confirmation dialog. No euphemisms.
    pub fn consequence(&self) -> &'static str {
        match self {
            Self::Place { .. } => "Moves a newly granted item into the first free backpack slot. You can move it again later.",
            Self::UseItem { .. } => "Consumes this item. The GC decides what it grants; this cannot be undone.",
            Self::UnlockCrate { .. } => "Consumes the key and opens the case. The contents cannot be undone or swapped.",
            Self::Craft { .. } => "Consumes every listed item. The result cannot be undone.",
            Self::TradeUp { .. } => "Consumes every listed item. The result cannot be undone.",
            Self::Delete { .. } => "DELETES THE ITEM PERMANENTLY. There is no undo and no recovery.",
            Self::GiftWrap { .. } => "Consumes the gift wrap and wraps the item.",
            Self::DeliverGift { .. } => "Sends the wrapped gift away permanently.",
            Self::UnwrapGift { .. } => "Unwraps the gift. The result cannot be undone.",
            Self::NameItem { .. } => "Consumes the name tag and renames the item permanently.",
            Self::RemoveName { .. } => "Removes the custom name. The old name is not recoverable.",
            Self::Paint { .. } => "Consumes the paint can and paints the item.",
            Self::RemoveAttribute { .. } => "Removes the attribute from the item. The old value is not recoverable.",
            Self::SetStyle { .. } => "Changes the item's style. Reversible by choosing another style.",
            Self::ApplyStrangePart { .. } => "Consumes the strange part and attaches it to the item.",
            Self::RemoveStrangePart { .. } => "Removes a strange part and its counted score. The score is not recoverable.",
            Self::ResetStrangeScores { .. } => "Resets the item's strange score counters to zero. Cannot be undone.",
            Self::StrangeCountTransfer { .. } => "Consumes the count transfer tool and moves the score to the destination item.",
            Self::ApplyXifier { .. } => "Consumes the strangifier/unusualifier and applies it. Cannot be undone.",
            Self::ApplyUpgradeCard { .. } => "Consumes the upgrade card and applies it to the item.",
            Self::RemoveUpgradeCard { .. } => "Removes the upgrade card's effect from the item.",
            Self::ApplyAutograph { .. } => "Consumes the autograph and applies it to the item.",
            Self::ConsumePaintKit { .. } => "Transforms the war paint into a new Decorated Weapon of the chosen definition. The war paint is consumed; no existing weapon is changed.",
            Self::Sort { .. } => "Asks the GC to sort the backpack. Does not consume items.",
            Self::Raw { .. } => "Sends an arbitrary GC packet. No validation, no safety checks, no undo.",
        }
    }

    /// Human-readable action with item names resolved where we know them.
    pub fn describe(&self, names: &BTreeMap<u64, String>) -> String {
        let name = |id: u64| {
            names
                .get(&id)
                .cloned()
                .unwrap_or_else(|| format!("item #{id}"))
        };
        match self {
            Self::Place { item, position } => {
                format!("Place {} into free slot {position}", name(*item))
            }
            Self::UseItem { item } => format!("Use {}", name(*item)),
            Self::UnlockCrate { key, item } => {
                if *key == 0 {
                    format!("Open {} without a key (keyless case)", name(*item))
                } else {
                    format!("Open {} with {}", name(*item), name(*key))
                }
            }
            Self::Craft { items, recipe } => format!(
                "Craft recipe {} from {}",
                recipe,
                join_names(items, names)
            ),
            Self::TradeUp { items } => format!("Trade up {}", join_names(items, names)),
            Self::Delete { item } => format!("Delete {}", name(*item)),
            Self::GiftWrap { wrap, item } => {
                format!("Wrap {} with {}", name(*item), name(*wrap))
            }
            Self::DeliverGift { gift, steam_id } => {
                format!("Deliver {} to Steam ID {steam_id}", name(*gift))
            }
            Self::UnwrapGift { gift } => format!("Unwrap {}", name(*gift)),
            Self::NameItem {
                nametag,
                item,
                name: new_name,
                description,
            } => format!(
                "Name {} \"{}\"{} using {}",
                name(*item),
                new_name,
                if *description { " (as description)" } else { "" },
                name(*nametag)
            ),
            Self::RemoveName { item } => format!("Remove the name of {}", name(*item)),
            Self::Paint { paint, item, pattern } => {
                format!("Paint {} with {} (pattern {pattern})", name(*item), name(*paint))
            }
            Self::RemoveAttribute { item, attribute } => {
                format!("Remove {} from {}", attribute.label(), name(*item))
            }
            Self::SetStyle { item, style } => format!("Set style {style} on {}", name(*item)),
            Self::ApplyStrangePart { part, item } => {
                format!("Apply {} to {}", name(*part), name(*item))
            }
            Self::ApplyXifier { xifier, item } => {
                format!("Apply {} to {}", name(*xifier), name(*item))
            }
            Self::RemoveStrangePart { item, score_type } => {
                format!("Remove strange part {score_type} from {}", name(*item))
            }
            Self::ResetStrangeScores { item } => format!("Reset strange scores on {}", name(*item)),
            Self::StrangeCountTransfer { tool, src, dest } => format!(
                "Transfer strange count with {} from {} to {}",
                name(*tool),
                name(*src),
                name(*dest)
            ),
            Self::ApplyUpgradeCard { card, item } => {
                format!("Apply {} to {}", name(*card), name(*item))
            }
            Self::RemoveUpgradeCard { item, attribute_index } => {
                format!("Remove upgrade card attribute {attribute_index} from {}", name(*item))
            }
            Self::ApplyAutograph { autograph, item } => {
                format!("Apply {} to {}", name(*autograph), name(*item))
            }
            Self::ConsumePaintKit {
                source_id,
                target_defindex,
            } => format!(
                "Transform war paint {} into a weapon (def {target_defindex})",
                name(*source_id)
            ),
            Self::Sort { sort_type } => format!("Sort backpack (type {sort_type})"),
            Self::Raw {
                msg_type,
                protobuf,
                hex,
            } => format!(
                "Raw {} message {msg_type}: {hex}",
                if *protobuf { "protobuf" } else { "legacy" }
            ),
        }
    }
}

fn join_names(ids: &[u64], names: &BTreeMap<u64, String>) -> String {
    ids.iter()
        .map(|id| {
            names
                .get(id)
                .cloned()
                .unwrap_or_else(|| format!("#{id}"))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

// ---------------------------------------------------------------- suggestions

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Suggestion {
    Use,
    Unbox,
    GiftWrap,
    UnwrapGift,
    DeliverGift,
    Name,
    Description,
    Paint,
    WarPaint,
    StrangePart,
    Xifier,
    Key,
}

impl Suggestion {
    pub fn label(self) -> &'static str {
        match self {
            Self::Use => "USE",
            Self::Unbox => "UNBOX",
            Self::GiftWrap => "WRAP",
            Self::UnwrapGift => "UNWRAP",
            Self::DeliverGift => "GIFT",
            Self::Name => "NAME",
            Self::Description => "DESCRIBE",
            Self::Paint => "PAINT",
            Self::WarPaint => "APPLY TO WEAPON",
            Self::StrangePart => "PART",
            Self::Xifier => "XIFIER",
            Self::Key => "KEY",
        }
    }
}

#[derive(Clone, Debug)]
pub struct UsableItem {
    pub id: u64,
    pub name: String,
    pub defindex: u32,
    pub suggestions: Vec<Suggestion>,
}

/// Guess what an item can do from its name and kind. This is deliberately a *suggestion*:
/// the user always confirms the exact action, and nothing is inferred from an untrusted
/// schema download without an explicit click.
/// Suggestions for one item, shared by the ACTIONS panel and the right-click menu.
pub fn suggestions_for_item(it: &ItemView) -> Vec<Suggestion> {
    let mut s = Vec::new();
    {
        let n = it.name.to_lowercase();
        if n.contains("stuffed stocking") || n.contains("backpack expander") {
            s.push(Suggestion::Use);
        }
        if n.contains("gift wrap") || n.contains("wrapped gift") {
            s.push(Suggestion::GiftWrap);
        }
        if n.contains("wrapped gift") {
            s.push(Suggestion::UnwrapGift);
            s.push(Suggestion::DeliverGift);
        }
        if n.contains("description tag") {
            s.push(Suggestion::Description);
        } else if n.contains("name tag") {
            s.push(Suggestion::Name);
        }
        if n.contains("strange part") {
            s.push(Suggestion::StrangePart);
        }
        if n.contains("strangifier") || n.contains("unusualifier") {
            s.push(Suggestion::Xifier);
        }
        if n.contains("war paint") {
            // A war paint is consumed into a NEW weapon (k_EMsgGCConsumePaintKit), never
            // applied with the legacy paint-can message (k_EMsgGCPaintItem).
            s.push(Suggestion::WarPaint);
        } else if n.contains("paint can")
            || n.contains("paint") && it.kind == crate::rules::Kind::Tool
        {
            s.push(Suggestion::Paint);
        }
        if n.contains("key") && n.contains("crate") {
            s.push(Suggestion::Key);
        }
        if it.kind == crate::rules::Kind::Crate || n.contains("case") {
            s.push(Suggestion::Unbox);
        }
    }
    s
}

pub fn usable_items(plan: &Plan) -> Vec<UsableItem> {
    let mut out = Vec::new();
    for it in &plan.items {
        let suggestions = suggestions_for_item(it);
        if !suggestions.is_empty() {
            out.push(UsableItem {
                id: it.id,
                name: it.name.clone(),
                defindex: it.defindex,
                suggestions,
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
    out
}

/// First free 1-based backpack slot. Valve's `AcknowledgeItem()` picks the same slot
/// when the player accepts a newly granted item in the pickup panel.
pub fn first_free_slot(plan: &Plan) -> Option<u32> {
    let used: BTreeSet<u32> = plan.items.iter().filter(|i| i.pos > 0).map(|i| i.pos).collect();
    (1..=plan.slots).find(|slot| !used.contains(slot))
}

/// Build the name map the confirmation dialog and reports use.
pub fn name_map(plan: &Plan) -> BTreeMap<u64, String> {
    plan.items
        .iter()
        .map(|it: &ItemView| (it.id, it.name.clone()))
        .collect()
}

// ------------------------------------------------------------- verification

/// A signature of everything that can change on an item besides its position.
fn item_signature(i: &crate::inventory::Item) -> String {
    format!(
        "{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
        i.position,
        i.def_index,
        i.quality,
        i.level,
        i.quantity,
        i.origin,
        i.in_use,
        i.style,
        i.custom_name,
        i.custom_desc,
        i.flags,
        i.attributes
            .iter()
            .map(|(d, v)| format!("{d}={v}"))
            .collect::<Vec<_>>()
            .join(",")
    )
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InventoryDiff {
    pub slots_before: u32,
    pub slots_after: u32,
    pub count_before: usize,
    pub count_after: usize,
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub changed: Vec<String>,
}

impl InventoryDiff {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty()
            && self.slots_before == self.slots_after
    }

    pub fn render(&self) -> String {
        let mut lines = Vec::new();
        if self.slots_before != self.slots_after {
            lines.push(format!(
                "backpack slots: {} -> {}",
                self.slots_before, self.slots_after
            ));
        }
        if self.count_before != self.count_after {
            lines.push(format!(
                "items: {} -> {}",
                self.count_before, self.count_after
            ));
        }
        for r in &self.removed {
            lines.push(format!("- {r}"));
        }
        for a in &self.added {
            lines.push(format!("+ {a}"));
        }
        for c in &self.changed {
            lines.push(format!("~ {c}"));
        }
        if lines.is_empty() {
            lines.push("no inventory change observed".into());
        }
        lines.join("\n")
    }
}

/// Compare two snapshots. Names come from the *before* plan where available; newly granted
/// items are labelled by defindex because the schema lookup happens later.
pub fn diff_inventories(
    before: &Inventory,
    after: &Inventory,
    names: &BTreeMap<u64, String>,
) -> InventoryDiff {
    let label = |id: u64, def: u32| {
        names
            .get(&id)
            .cloned()
            .unwrap_or_else(|| format!("new item #{id} (def {def})"))
    };
    let before_ids: BTreeSet<u64> = before.items.iter().map(|i| i.id).collect();
    let after_ids: BTreeSet<u64> = after.items.iter().map(|i| i.id).collect();

    let removed = before
        .items
        .iter()
        .filter(|i| !after_ids.contains(&i.id))
        .map(|i| label(i.id, i.def_index))
        .collect();
    let added = after
        .items
        .iter()
        .filter(|i| !before_ids.contains(&i.id))
        .map(|i| label(i.id, i.def_index))
        .collect();
    let changed = after
        .items
        .iter()
        .filter_map(|i| {
            before.find(i.id).and_then(|old| {
                if item_signature(old) != item_signature(i) {
                    Some(label(i.id, i.def_index))
                } else {
                    None
                }
            })
        })
        .collect();

    InventoryDiff {
        slots_before: before.slots,
        slots_after: after.slots,
        count_before: before.items.len(),
        count_after: after.items.len(),
        added,
        removed,
        changed,
    }
}

// ---------------------------------------------------------------- execution

/// What actually happened, as opposed to what we asked for. Never trust the send call.
#[derive(Clone, Debug)]
pub struct ActionReport {
    pub description: String,
    /// One line per GC response, if the action has a dedicated response.
    pub responses: Vec<String>,
    pub diff: InventoryDiff,
    /// Human-readable status derived from BOTH the GC reply and the refresh.
    pub status: String,
    /// True only when every signal we expected was actually observed.
    pub ok: bool,
}

impl ActionReport {
    pub fn format(&self) -> String {
        let mut lines = vec![format!("{} — {}", self.description, self.status)];
        lines.extend(self.responses.iter().cloned());
        lines.push(self.diff.render());
        if !self.ok {
            lines.push("unconfirmed: check ownership, tradability and item type before retrying".into());
        }
        lines.join("\n")
    }

    pub fn evidence(&self) -> String {
        if self.diff.is_empty() {
            "no observable inventory change".into()
        } else {
            "inventory change confirmed by fresh GC refresh".into()
        }
    }
}

/// Send an action, wait for its GC reply, then refresh the SO cache and diff the bag.
///
/// The confirmation gate lives in the UI/CLI, not here: this function is the single
/// place that mutates inventory, and it always reports what the GC did rather than
/// what we hoped it did. An empty response list is never treated as success.
pub fn execute(session: &mut Session, action: &Action, plan: &Plan) -> Result<ActionReport> {
    let names = name_map(plan);
    let before = session.inv.clone();
    let ids = crate::wire::response_ids(action);

    // Fresh response window: a reply can arrive between SendMessage and the first poll.
    session.recent.clear();
    crate::wire::send_action(&session.bridge, action)?;

    let mut responses = Vec::new();
    if !ids.is_empty() {
        if let Some((msg_type, payload)) = session.wait_for_response(ids, Duration::from_secs(8)) {
            responses.push(crate::wire::interpret_response(action, msg_type, &payload));
        }
    }

    // Absorb SO_UPDATE / SO_DESTROY / SO_CREATE before asking for a full cache.
    session.settle(Duration::from_millis(600), Duration::from_secs(6));
    session.refresh(Duration::from_secs(25))?;

    let after = session.inv.clone();
    let diff = diff_inventories(&before, &after, &names);

    let has_reply = !ids.is_empty();
    let reply_ok = has_reply
        && !responses.is_empty()
        && responses
            .iter()
            .all(|r| crate::wire::response_is_ok(action, r));
    let changes_seen = !diff.is_empty();
    let expected_change = action.expects_inventory_change();
    // Never default to success: an action is OK only when at least one real signal
    // (a GC OK reply or a visible inventory change) was actually observed.
    let ok = if expected_change {
        if has_reply {
            reply_ok && changes_seen
        } else {
            changes_seen
        }
    } else {
        reply_ok
    };

    let status = match (has_reply, reply_ok, changes_seen, expected_change) {
        (true, true, true, _) => "GC OK + INVENTORY VERIFIED",
        (true, true, false, false) => "GC OK (no inventory diff expected)",
        (true, true, false, true) => "GC OK BUT NO INVENTORY CHANGE OBSERVED — UNCONFIRMED",
        (true, false, _, _) => "GC REJECTED / NO REPLY — UNCONFIRMED",
        (false, _, true, _) => "INVENTORY CHANGED (no dedicated GC reply)",
        (false, _, false, true) => "NO OBSERVABLE CHANGE — UNCONFIRMED",
        (false, _, false, false) => "SENT WITHOUT CONFIRMATION — UNCONFIRMED",
    };

    Ok(ActionReport {
        description: action.describe(&names),
        responses,
        diff,
        status: status.into(),
        ok,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: u64, def: u32) -> crate::inventory::Item {
        crate::inventory::Item {
            equipped: Vec::new(),
            is_new: false,
            id,
            position: 1,
            inventory: 0,
            def_index: def,
            quality: 6,
            level: 5,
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
    fn diff_reports_consumed_tool_and_grant() {
        let mut before = Inventory::default();
        before.slots = 300;
        before.items.push(item(1, 100)); // key
        before.items.push(item(2, 200)); // case
        let mut after = Inventory::default();
        after.slots = 300;
        after.items.push(item(3, 300)); // grant
        let names = BTreeMap::from([(1, "Key".into()), (2, "Case".into())]);
        let d = diff_inventories(&before, &after, &names);
        assert_eq!(d.removed, vec!["Key", "Case"]);
        assert_eq!(d.added, vec!["new item #3 (def 300)"]);
        assert!(!d.is_empty());
    }

    #[test]
    fn diff_detects_backpack_expansion() {
        let mut before = Inventory::default();
        before.slots = 300;
        before.items.push(item(1, 42));
        let mut after = before.clone();
        after.slots = 316;
        let d = diff_inventories(&before, &after, &BTreeMap::new());
        assert_eq!((d.slots_before, d.slots_after), (300, 316));
    }

    #[test]
    fn style_change_is_a_change_not_a_consumption() {
        let mut before = Inventory::default();
        before.items.push(item(1, 42));
        let mut after = before.clone();
        after.items[0].style = 3;
        let d = diff_inventories(&before, &after, &BTreeMap::new());
        assert_eq!(d.changed.len(), 1);
        assert!(d.added.is_empty() && d.removed.is_empty());
    }

    #[test]
    fn consuming_actions_expect_a_visible_change() {
        assert!(Action::Delete { item: 1 }.expects_inventory_change());
        assert!(Action::UseItem { item: 1 }.expects_inventory_change());
        assert!(!Action::Sort { sort_type: 0 }.expects_inventory_change());
        assert!(
            !Action::Raw {
                msg_type: 1,
                protobuf: false,
                hex: "00".into()
            }
            .expects_inventory_change()
        );
    }

    #[test]
    fn keyless_case_does_not_name_item_zero() {
        let action = Action::UnlockCrate { key: 0, item: 42 };
        let names = BTreeMap::from([(42, "Case".into())]);
        assert_eq!(action.targets(), vec![42]);
        assert!(action.describe(&names).contains("without a key"));
    }

    #[test]
    fn all_actions_report_a_consequence() {
        let actions = vec![
            Action::UseItem { item: 1 },
            Action::Delete { item: 1 },
            Action::Sort { sort_type: 0 },
            Action::Raw { msg_type: 1, protobuf: false, hex: "00".into() },
        ];
        for a in actions {
            assert!(!a.consequence().is_empty(), "{}", a.verb());
            assert!(!a.describe(&BTreeMap::new()).is_empty(), "{}", a.verb());
        }
    }
}
