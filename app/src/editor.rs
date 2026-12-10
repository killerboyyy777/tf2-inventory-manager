//! The planned inventory — an editable copy of the backpack that never touches
//! Steam until the user hits Apply.
//!
//! `current` is the last known truth from the GC; `layout` is what the user is
//! building. Every operation works on `layout` only.

use crate::pipeline::{ItemView, Plan};
use crate::rules::{self, Kind};
use std::collections::{BTreeMap, BTreeSet, HashMap};

pub const SLOTS_PER_PAGE: u32 = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortKey {
    ClassSlotName,
    Name,
    Quality,
    Level,
    Defindex,
    Slot,
    /// The game's Date sort; item ids are allocated in grant order.
    Date,
}

pub struct Editor {
    pub slots: u32,
    /// planned layout: slot -> item id
    pub layout: BTreeMap<u32, u64>,
    /// last known truth: slot -> item id
    pub current: BTreeMap<u32, u64>,
    pub items: HashMap<u64, ItemView>,
    pub selection: BTreeSet<u64>,
    /// anchor for shift-range selection
    pub anchor: Option<u64>,
    /// drag state
    pub dragging: Option<u64>,
    /// "empty planned bag": the layout starts blank and only holds what the user has
    /// dragged in. Everything else keeps its current slot, so `diff()` emits only the
    /// moves that were actually made.
    pub empty_plan: bool,
    /// true when the current drag started on the PLANNED panel; a drag that starts on
    /// CURRENT must never edit the plan
    pub drag_from_plan: bool,
    /// keep the gaps a selection had in the live bag when it is dropped
    pub remember_layout: bool,
    /// what to do when a move does not fit where it was dropped
    pub overflow: crate::settings::MoveOverflow,
    /// undo/redo: snapshots of `layout` (+ the empty-plan flag) taken before each edit
    pub(crate) history: Vec<Snapshot>,
    pub(crate) future: Vec<Snapshot>,
}

#[derive(Clone)]
pub(crate) struct Snapshot {
    layout: BTreeMap<u32, u64>,
    empty_plan: bool,
}

impl Editor {
    pub fn from_plan(plan: &Plan) -> Self {
        let current: BTreeMap<u32, u64> = plan
            .items
            .iter()
            .filter(|i| i.pos > 0)
            .map(|i| (i.pos, i.id))
            .collect();
        let items = plan.items.iter().map(|i| (i.id, i.clone())).collect();
        Editor {
            slots: plan.slots,
            layout: current.clone(),
            current,
            items,
            selection: BTreeSet::new(),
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

    pub fn reset(&mut self, plan: &Plan) {
        *self = Editor::from_plan(plan);
    }

    pub fn item(&self, id: u64) -> Option<&ItemView> {
        self.items.get(&id)
    }


    /// Where an item sits for shape purposes: its planned slot when it has one, otherwise
    /// the slot it lives in. Items dragged straight out of CURRENT have no planned slot
    /// yet, and without this the gaps between them collapse when they land in the plan.
    fn source_slot(&self, id: u64) -> Option<u32> {
        self.slot_of(id).or_else(|| {
            self.current
                .iter()
                .find(|(_, v)| **v == id)
                .map(|(k, _)| *k)
        })
    }

    pub fn slot_of(&self, id: u64) -> Option<u32> {
        self.layout.iter().find(|(_, v)| **v == id).map(|(k, _)| *k)
    }

    pub fn is_dirty(&self) -> bool {
        self.layout != self.current
    }

    /// Number of items that would move. Counts in place: the UI asks for this every frame,
    /// and `diff()` builds a Vec of every move, which is wasteful with a full bag selected.
    pub fn change_count(&self) -> usize {
        let moved = self
            .layout
            .iter()
            .filter(|(slot, id)| self.current.get(slot) != Some(id))
            .count();
        // A cleared/partial plan leaves live items with no planned slot at all.
        let removed = self
            .current
            .keys()
            .filter(|slot| !self.layout.contains_key(*slot))
            .count();
        moved + removed
    }

    pub fn pages(&self) -> u32 {
        std::cmp::max(1, self.slots.div_ceil(SLOTS_PER_PAGE))
    }

    /// Occupied slots in the planned layout.
    pub fn occupied(&self) -> BTreeSet<u32> {
        self.layout.keys().copied().collect()
    }

    pub fn free_slots(&self) -> Vec<u32> {
        let used = self.occupied();
        (1..=self.slots).filter(|s| !used.contains(s)).collect()
    }

    // ---------------------------------------------------------------- selection

    pub fn select_only(&mut self, id: u64) {
        self.selection.clear();
        self.selection.insert(id);
        self.anchor = Some(id);
    }

    pub fn toggle(&mut self, id: u64) {
        if !self.selection.remove(&id) {
            self.selection.insert(id);
        }
        self.anchor = Some(id);
    }

    /// Shift-click: select every item between the anchor and `id` by slot order.
    pub fn extend_to(&mut self, id: u64) {
        self.extend_to_visible(id, None);
    }

    /// Shift-click range selection. `visible` is the set the filter is showing: items hidden
    /// between the anchor and the click must not be swept up, or they get moved while never
    /// looking selected.
    pub fn extend_to_visible(
        &mut self,
        id: u64,
        visible: Option<&std::collections::HashSet<u64>>,
    ) {
        let Some(anchor) = self.anchor else {
            self.select_only(id);
            return;
        };
        // A shift range lives inside ONE bag. The plan and the live backpack are separate
        // coordinate spaces - slot 5 of the plan has nothing to do with slot 5 of CURRENT -
        // and the old code looked the two ends up in either space and then swept BOTH maps
        // between them. In side-by-side that dragged in everything from the anchor to the
        // click across the whole bag.
        let anchor_in_plan = self.layout.values().any(|v| *v == anchor);
        let space = if anchor_in_plan { &self.layout } else { &self.current };
        let pos_in = |want: u64| {
            space
                .iter()
                .find(|(_, v)| **v == want)
                .map(|(slot, _)| *slot)
        };
        let (Some(a), Some(b)) = (pos_in(anchor), pos_in(id)) else {
            // the click is in the other bag: that is a fresh selection, not a range
            self.select_only(id);
            return;
        };
        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
        let in_range: Vec<u64> = space
            .iter()
            .filter(|(slot, _)| **slot >= lo && **slot <= hi)
            .map(|(_, item)| *item)
            .filter(|item| visible.map(|v| v.contains(item)).unwrap_or(true))
            .collect();
        for item in in_range {
            self.selection.insert(item);
        }
    }

    pub fn clear_selection(&mut self) {
        self.selection.clear();
        self.anchor = None;
    }

    /// Select every item that satisfies `pred`.
    pub fn select_where(&mut self, pred: impl Fn(&ItemView) -> bool) {
        self.selection = self
            .items
            .values()
            .filter(|i| pred(i))
            .map(|i| i.id)
            .collect();
    }


    /// Blank the planned bag again, whether or not it is already in empty mode.
    pub fn clear_plan(&mut self) {
        self.checkpoint();
        self.layout.clear();
        self.empty_plan = true;
        self.selection.clear();
        self.dragging = None;
        self.anchor = None;
    }


    /// Drop a selection on a page tab: it goes into that page's free slots in reading
    /// order, without displacing anything. Returns false when the page has no room.
    pub fn move_selection_to_page_gap(&mut self, page: u32) -> bool {
        let first = page.saturating_sub(1) * SLOTS_PER_PAGE + 1;
        let last = first + SLOTS_PER_PAGE - 1;
        if first < 1 || last > self.slots {
            return false;
        }
        let mut ids: Vec<u64> = self
            .selection
            .iter()
            .copied()
            .filter(|id| self.source_slot(*id).is_some())
            .collect();
        // (slot, id): a set has no order of its own, and packing needs a stable one
        ids.sort_by_key(|id| (self.source_slot(*id).unwrap_or(u32::MAX), *id));
        if ids.is_empty() {
            return false;
        }
        // An empty page keeps the shape: the block lands as far into the new page as it
        // sat into its own page, so 5 items in row 1 plus 2 at the end of row 5 stay that
        // way instead of being packed one after another.
        let page_is_empty = self.remember_layout
            && !(first..=last).any(|s| self.layout.contains_key(&s));
        if page_is_empty {
            let anchor = ids[0];
            if let Some(anchor_slot) = self.source_slot(anchor) {
                let offset_in_page = (anchor_slot - 1) % SLOTS_PER_PAGE;
                self.move_selection_to(first + offset_in_page);
                return true;
            }
            return false;
        }
        let free: Vec<u32> = (first..=last)
            .filter(|s| !self.layout.contains_key(s))
            .collect();
        if free.len() < ids.len() {
            return false;
        }
        self.checkpoint();
        for (id, slot) in ids.iter().zip(free.iter()) {
            if let Some(from) = self.slot_of(*id) {
                self.layout.remove(&from);
            }
            self.layout.insert(*slot, *id);
        }
        true
    }


    /// Drag an item back onto CURRENT: it goes home to its live slot, so the plan stops
    /// moving it. Whatever was planned for that slot takes over the dragged item's old
    /// planned slot, which keeps the plan complete.
    pub fn return_to_live(&mut self, ids: &[u64]) {
        if ids.is_empty() {
            return;
        }
        self.checkpoint();
        for id in ids {
            let id = *id;
            let old = self.slot_of(id);
            self.layout.retain(|_, v| *v != id);
            // empty plan: "back to current" simply means it is no longer planned
            if self.empty_plan {
                continue;
            }
            let Some(live) = self
                .current
                .iter()
                .find(|(_, v)| **v == id)
                .map(|(k, _)| *k)
            else {
                continue;
            };
            if let Some(occupant) = self.layout.get(&live).copied() {
                if let Some(slot) = old {
                    self.layout.insert(slot, occupant);
                }
            }
            self.layout.insert(live, id);
        }
        self.selection.clear();
        self.dragging = None;
    }

    // ---------------------------------------------------------------- undo / redo

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            layout: self.layout.clone(),
            empty_plan: self.empty_plan,
        }
    }

    /// Record the current state before an edit. Clears the redo stack, as any editor does.
    fn checkpoint(&mut self) {
        const LIMIT: usize = 100;
        self.history.push(self.snapshot());
        if self.history.len() > LIMIT {
            self.history.remove(0);
        }
        self.future.clear();
    }

    pub fn can_undo(&self) -> bool {
        !self.history.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.future.is_empty()
    }

    pub fn undo(&mut self) -> bool {
        let Some(prev) = self.history.pop() else {
            return false;
        };
        self.future.push(self.snapshot());
        self.layout = prev.layout;
        self.empty_plan = prev.empty_plan;
        self.selection.clear();
        self.dragging = None;
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(next) = self.future.pop() else {
            return false;
        };
        self.history.push(self.snapshot());
        self.layout = next.layout;
        self.empty_plan = next.empty_plan;
        self.selection.clear();
        self.dragging = None;
        true
    }

    // ------------------------------------------------------------------- moves

    /// Start from a blank bag, or go back to a copy of the current one.
    ///
    /// In "empty" mode the layout holds only what has been dragged in; an item that is not
    /// in the layout keeps its current slot, which is why an untouched empty plan produces
    /// no moves at all.
    pub fn set_empty_plan(&mut self, empty: bool) {
        if empty == self.empty_plan {
            return;
        }
        self.checkpoint();
        self.empty_plan = empty;
        self.selection.clear();
        self.dragging = None;
        if empty {
            self.layout.clear();
        } else {
            self.layout = self.current.clone();
        }
    }


    /// Items that are in the live bag but not in the plan yet (empty-plan mode only).
    /// The UI highlights these on the CURRENT side so you can see what still needs a home.
    pub fn unplaced(&self) -> BTreeSet<u64> {
        if !self.empty_plan {
            return BTreeSet::new();
        }
        let placed: BTreeSet<u64> = self.layout.values().copied().collect();
        self.current
            .values()
            .copied()
            .filter(|id| !placed.contains(id))
            .collect()
    }


    /// Place `id` at `slot`, swapping with whatever is there.
    pub fn place(&mut self, id: u64, slot: u32) {
        self.checkpoint();
        if slot == 0 || slot > self.slots {
            return;
        }
        let from = self.slot_of(id);
        let occupant = self.layout.get(&slot).copied();
        match (from, occupant) {
            (Some(f), Some(o)) if o != id => {
                self.layout.insert(f, o);
                self.layout.insert(slot, id);
            }
            _ => {
                if let Some(f) = from {
                    self.layout.remove(&f);
                }
                self.layout.insert(slot, id);
            }
        }
    }

    /// Move the selection so the **anchor** lands on `start_slot`, keeping the shape.
    ///
    /// Dropping two items that sit three slots apart must put them three slots apart at the
    /// destination, not pack them next to each other: every selected item keeps its offset
    /// from the item being dragged. Each drop is an insert - an occupant of a target slot is
    /// carried forward one slot at a time until the chain reaches a gap - so a drop near the
    /// end of a page spills onto the next page instead of evaporating.
    ///
    /// The anchor is the item under the cursor (`dragging`); for moves with no drag, such as
    /// "move to page", it is the selected item that currently sits earliest in the bag.
    pub fn move_selection_to(&mut self, start_slot: u32) {
        self.checkpoint();
        if self.selection.is_empty() || start_slot == 0 || start_slot > self.slots {
            return;
        }

        let mut ids: Vec<u64> = self.selection.iter().copied().collect();
        // (live slot, id): a set has no order of its own, and packing needs a stable one
        ids.sort_by_key(|id| (self.source_slot(*id).unwrap_or(u32::MAX), *id));

        // anchor: the dragged item when it is part of the selection, else the first one
        let anchor_id = self
            .dragging
            .filter(|d| self.selection.contains(d))
            .or_else(|| ids.first().copied());
        // `source_slot`, not `slot_of`: in an empty plan the dragged item has no planned
        // slot yet, and anchoring on the top-left item instead slid the whole block.
        let anchor_slot = anchor_id
            .and_then(|id| self.source_slot(id))
            .or_else(|| ids.first().and_then(|id| self.source_slot(*id)))
            .unwrap_or(start_slot);

        // Where the block would end if it started at `start_slot`, then let the overflow
        // setting decide what happens when that does not fit.
        // With "remember layout" off the block is packed: each item moves up by its rank in
        // the selection, so nothing keeps a gap.
        let rank: std::collections::HashMap<u64, u32> = ids
            .iter()
            .enumerate()
            .map(|(i, id)| (*id, i as u32))
            .collect();
        // Signed: the anchor is the item under the cursor, so items above it have a
        // negative offset. Clamping those to zero is what used to flatten a group into
        // "one space between" when the grabbed item was not the top-left one.
        // The shape is only worth keeping when the whole block fits on one page. A
        // selection gathered by the search filter can span hundreds of live slots, and
        // carrying that span across a drop dragged every item in between along with it.
        let raw_span = ids
            .iter()
            .map(|id| {
                let src = self.source_slot(*id).unwrap_or(anchor_slot) as i64;
                (src - anchor_slot as i64).abs()
            })
            .max()
            .unwrap_or(0);
        // an item with no known position cannot keep its place - pack in that case too
        let all_known = ids.iter().all(|id| self.source_slot(*id).is_some());
        // Keep the shape when the selection is a block, however many pages it covers: a
        // selection that fills pages 6-11 spans 300 slots but has no gaps, and packing it
        // would still be right - except that the gaps rule below used to reject it.
        let distinct: std::collections::HashSet<u32> = ids
            .iter()
            .filter_map(|id| self.source_slot(*id))
            .collect();
        // "Dense" has to allow real gaps: pages 5-7 half full is still one block the user
        // dragged, and packing it collapsed the spacing. Only a selection that is a thin
        // scattering over a huge span (the search-filter case) gets packed.
        let dense = !distinct.is_empty()
            && (distinct.len() as f64) * 3.0 >= (raw_span + 1) as f64;
        let keep_shape = self.remember_layout
            && all_known
            && (raw_span < SLOTS_PER_PAGE as i64 || dense);
        let offset_of = |e: &Self, id: u64| -> i64 {
            if keep_shape {
                let src = e.source_slot(id).unwrap_or(anchor_slot) as i64;
                src - anchor_slot as i64
            } else {
                rank.get(&id).copied().unwrap_or(0) as i64
            }
        };
        // The block's own extent, not its distance from the anchor. Grabbing an item in the
        // middle of a multi-page selection gives negative offsets to everything above it, and
        // the old `.max(1)` clamp dropped all of those onto slot 1 - the layout collapsed.
        let offsets: Vec<i64> = ids.iter().map(|id| offset_of(self, *id)).collect();
        let min_off = offsets.iter().copied().min().unwrap_or(0).min(0);
        let max_off = offsets.iter().copied().max().unwrap_or(0).max(0);
        let span = (max_off - min_off) as u32;
        // The grabbed item lands on the drop slot (that is what dragging feels like); the
        // rest of the block hangs off it. When that would push the block past either end,
        // the WHOLE block shifts by one amount - never per-item clamping, which is what
        // stacked everything on slot 1 and collapsed the layout.
        let anchor_off = offsets
            .get(ids.iter().position(|id| Some(*id) == anchor_id).unwrap_or(0))
            .copied()
            .unwrap_or(0);
        let mut base = start_slot as i64 - anchor_off;
        let page_first = (start_slot.saturating_sub(1) / SLOTS_PER_PAGE) * SLOTS_PER_PAGE + 1;
        let page_last = page_first + SLOTS_PER_PAGE - 1;
        match self.overflow {
            crate::settings::MoveOverflow::StayOnPage => {
                // Slide only when the block STARTS on the page it was dropped on: a block
                // that already reaches back into the previous page (grabbing a lower item)
                // must keep its shape rather than being shoved down to fit.
                if base + max_off > page_last as i64 && base + min_off >= page_first as i64 {
                    base -= (base + max_off) - page_last as i64;
                }
            }
            crate::settings::MoveOverflow::Revert => {
                if base + max_off > self.slots as i64 || base + min_off < 1 {
                    return;
                }
            }
            crate::settings::MoveOverflow::Wrap => {}
        }
        if base + min_off < 1 {
            base = 1 - min_off;
        }
        if base + max_off > self.slots as i64 {
            base = self.slots as i64 - max_off;
        }
        if base < 1 {
            return;
        }

        // (target slot, id) with the original spacing preserved
        let mut targets: Vec<(u32, u64)> = ids
            .iter()
            .map(|id| {
                let raw = (base + offset_of(self, *id)).max(1) as u32;
                let slot = match self.overflow {
                    // wrapping means the last page continues at slot 1
                    crate::settings::MoveOverflow::Wrap => ((raw - 1) % self.slots) + 1,
                    _ => raw.min(self.slots),
                };
                (slot, *id)
            })
            .collect();
        targets.sort_by_key(|(slot, _)| *slot);

        // Wrapping a block wider than the bag can map two items to the same slot. Rather
        // than silently overwriting one, park the whole selection in distinct slots.
        let mut seen_slots = std::collections::HashSet::new();
        if targets.iter().any(|(slot, _)| !seen_slots.insert(*slot)) {
            let selected: std::collections::HashSet<u64> = ids.iter().copied().collect();
            let mut free: Vec<u32> = (1..=self.slots)
                .filter(|s| {
                    self.layout
                        .get(s)
                        .map_or(true, |id| selected.contains(id))
                })
                .collect();
            if free.len() >= ids.len() {
                let mut next = self.layout.clone();
                for (id, slot) in ids.iter().zip(free.iter()) {
                    next.insert(*slot, *id);
                }
                self.layout = next;
                return;
            }
        }

        // Items arriving from CURRENT have no plan slot to vacate, so anything they land on
        // has nowhere to go and used to be dumped in the first free slot (the empty pages
        // the user had just made). When the selection is incoming and a target is taken,
        // fill the free slots in reading order instead - nothing unselected ever moves.
        let before_probe: std::collections::HashSet<u64> = self.layout.values().copied().collect();
        let incoming = ids.iter().all(|id| !before_probe.contains(id));
        if incoming {
            let blocked = targets
                .iter()
                .any(|(slot, _)| self.layout.contains_key(&(*slot).max(1)));
            if blocked {
                let mut free: Vec<u32> = (start_slot..=self.slots)
                    .filter(|s| !self.layout.contains_key(s))
                    .collect();
                if free.len() < ids.len() {
                    free.extend((1..start_slot).filter(|s| !self.layout.contains_key(s)));
                }
                if free.len() >= ids.len() {
                    let mut next = self.layout.clone();
                    for (id, slot) in ids.iter().zip(free.iter()) {
                        next.insert(*slot, *id);
                    }
                    self.layout = next;
                    return;
                }
            }
        }

        // Where everything sat before the move. The old code read this *after* deleting the
        // selected items, so the "vacated" list was always empty and every displaced item was
        // thrown at the first free slot anywhere - items "came out of nowhere".
        let before: std::collections::HashMap<u64, u32> =
            self.layout.iter().map(|(slot, id)| (*id, *slot)).collect();
        let mut next = self.layout.clone();
        let mut freed: Vec<u32> = Vec::new();
        for (_, id) in &targets {
            if let Some(slot) = before.get(id).copied() {
                next.remove(&slot);
                freed.push(slot);
            }
        }
        freed.sort_unstable();

        // Place the selection, collecting whoever was sitting on those slots.
        let mut displaced: Vec<(u32, u64)> = Vec::new();
        for (target, id) in targets {
            let at = target.max(1);
            if let Some(existing) = next.remove(&at) {
                displaced.push((before.get(&existing).copied().unwrap_or(at), existing));
            }
            next.insert(at, id);
        }
        // Displaced items take the slots the selection freed, in slot order, so a block that
        // slides forward swaps with the block it lands on instead of scattering.
        displaced.sort_unstable();
        // collected up front: the closure would hold `next` borrowed while it is written
        let free_slots: Vec<u32> = freed.into_iter().filter(|s| !next.contains_key(s)).collect();
        let mut homes = free_slots.into_iter();
        for (_, occupant) in displaced {
            let home = homes.next().or_else(|| (1..=self.slots).find(|s| !next.contains_key(s)));
            if let Some(slot) = home {
                next.insert(slot, occupant);
            }
        }

        self.layout = next;
    }

    /// Pull every item forward so the bag has no gaps.
    pub fn compact(&mut self) -> usize {
        self.checkpoint();
        let mut ids: Vec<(u32, u64)> = self.layout.iter().map(|(s, i)| (*s, *i)).collect();
        ids.sort_by_key(|(slot, _)| *slot);
        self.layout.clear();
        for (n, (_, id)) in ids.iter().enumerate() {
            self.layout.insert(n as u32 + 1, *id);
        }
        ids.len()
    }

    /// Sort the whole planned bag in place (fills slots 1..n).
    pub fn sort_all(&mut self, keys: &[SortKey], descending: bool) {
        self.checkpoint();
        let mut ids: Vec<u64> = self.layout.values().copied().collect();
        if ids.len() < 2 {
            return;
        }
        ids.sort_by(|a, b| {
            // A restored plan can name items that are no longer in the bag. Never index
            // the map directly: fall back to a stable order for unknown IDs.
            let (ia, ib) = match (self.items.get(a), self.items.get(b)) {
                (Some(ia), Some(ib)) => (ia, ib),
                _ => return a.cmp(b),
            };
            let mut ord = std::cmp::Ordering::Equal;
            for key in keys {
                ord = self.sort_key(ia, ib, *key);
                if ord != std::cmp::Ordering::Equal {
                    break;
                }
            }
            if descending {
                ord.reverse()
            } else {
                ord
            }
        });
        self.layout.clear();
        for (n, id) in ids.into_iter().enumerate() {
            self.layout.insert(n as u32 + 1, id);
        }
    }

    pub fn move_selection_to_page(&mut self, page: u32) {
        let start = (page.saturating_sub(1)) * SLOTS_PER_PAGE + 1;
        self.move_selection_to(start);
    }

    pub fn move_selection_to_end(&mut self) {
        let free = self.free_slots();
        let n = self.selection.len();
        if free.len() < n {
            return;
        }
        let start = free[free.len() - n];
        self.move_selection_to(start);
    }

    pub fn move_selection_to_start(&mut self) {
        self.move_selection_to(1);
    }

    // ------------------------------------------------------------------ sorting

    fn sort_key(&self, a: &ItemView, b: &ItemView, key: SortKey) -> std::cmp::Ordering {
        match key {
            SortKey::ClassSlotName => rules::class_rank(&[a.class.split('+').next().unwrap_or("").to_string()])
                .cmp(&rules::class_rank(&[b.class.split('+').next().unwrap_or("").to_string()]))
                .then(rules::slot_rank(&a.slot).cmp(&rules::slot_rank(&b.slot)))
                .then(a.name.cmp(&b.name)),
            SortKey::Name => a.name.cmp(&b.name),
            SortKey::Quality => a.quality.cmp(&b.quality),
            SortKey::Level => a.level.cmp(&b.level),
            SortKey::Defindex => a.defindex.cmp(&b.defindex),
            SortKey::Slot => rules::slot_rank(&a.slot).cmp(&rules::slot_rank(&b.slot)),
            SortKey::Date => a.id.cmp(&b.id),
        }
    }

    /// Reorder the selection *within the slots it already occupies*.
    pub fn sort_selection(&mut self, keys: &[SortKey], descending: bool) {
        self.checkpoint();
        let mut ids: Vec<u64> = self.selection.iter().copied().collect();
        if ids.len() < 2 {
            return;
        }
        let mut slots: Vec<u32> = ids.iter().filter_map(|id| self.slot_of(*id)).collect();
        slots.sort_unstable();
        if slots.len() != ids.len() {
            return;
        }

        ids.sort_by(|a, b| {
            // A restored plan can name items that are no longer in the bag. Never index
            // the map directly: fall back to a stable order for unknown IDs.
            let (ia, ib) = match (self.items.get(a), self.items.get(b)) {
                (Some(ia), Some(ib)) => (ia, ib),
                _ => return a.cmp(b),
            };
            let mut ord = std::cmp::Ordering::Equal;
            for key in keys {
                ord = self.sort_key(ia, ib, *key);
                if ord != std::cmp::Ordering::Equal {
                    break;
                }
            }
            if descending {
                ord.reverse()
            } else {
                ord
            }
        });

        for (slot, id) in slots.into_iter().zip(ids) {
            self.layout.insert(slot, id);
        }
    }

    // ------------------------------------------- unique weapon collection (§5)

    /// One copy of each distinct Unique weapon goes to the end, in class → slot →
    /// name order. Duplicates that are craftable *and* tradeable go to the front.
    /// The copy kept in the collection prefers uncraftable, then untradeable.
    pub fn dedupe_unique_weapons(&mut self) -> DedupeReport {
        self.checkpoint();
        // group by defindex among Unique weapons
        let mut groups: BTreeMap<u32, Vec<u64>> = BTreeMap::new();
        for item in self.items.values() {
            if item.kind == Kind::Weapon && item.quality == rules::QUALITY_UNIQUE {
                groups.entry(item.defindex).or_default().push(item.id);
            }
        }

        let mut keep: Vec<u64> = Vec::new();
        let mut dupes: Vec<u64> = Vec::new();
        let mut leftovers: Vec<u64> = Vec::new();

        for ids in groups.values_mut() {
            ids.sort_by_key(|id| {
                let i = &self.items[id];
                // prefer uncraftable (false sorts first), then untradeable
                (i.craftable == Some(true), i.tradable == Some(true), i.defindex, *id)
            });
            let collection_copy = ids[0];
            keep.push(collection_copy);
            for id in &ids[1..] {
                let item = &self.items[id];
                // duplicate weapons: keep the copy that is actually tradable and craftable
                if item.craftable == Some(true) && item.tradable == Some(true) {
                    dupes.push(*id);
                } else {
                    // never put an ineligible item into the crafting section
                    leftovers.push(*id);
                }
            }
        }

        if keep.is_empty() {
            return DedupeReport::default();
        }

        let by_key = |e: &Editor, a: &u64, b: &u64| -> std::cmp::Ordering {
            let (ia, ib) = (&e.items[a], &e.items[b]);
            rules::class_rank(&[ia.class.split('+').next().unwrap_or("").to_string()])
                .cmp(&rules::class_rank(&[ib.class.split('+').next().unwrap_or("").to_string()]))
                .then(rules::slot_rank(&ia.slot).cmp(&rules::slot_rank(&ib.slot)))
                .then(ia.name.cmp(&ib.name))
                .then(ia.defindex.cmp(&ib.defindex))
        };
        keep.sort_by(|a, b| by_key(self, a, b));
        dupes.sort_by(|a, b| by_key(self, a, b));
        leftovers.sort_by(|a, b| by_key(self, a, b));

        let affected: BTreeSet<u64> = keep
            .iter()
            .chain(dupes.iter())
            .chain(leftovers.iter())
            .copied()
            .collect();

        // detach affected items, remember everyone else's slot
        let mut fixed: BTreeMap<u32, u64> = self
            .layout
            .iter()
            .filter(|(_, id)| !affected.contains(id))
            .map(|(s, id)| (*s, *id))
            .collect();
        let mut all_slots: Vec<u32> = (1..=self.slots).collect();
        all_slots.retain(|s| !fixed.contains_key(s));

        // duplicates at the front
        let front_count = dupes.len();
        for (slot, id) in all_slots.iter().take(front_count).zip(dupes.iter()) {
            fixed.insert(*slot, *id);
        }
        // leftover duplicates right after them (still near the front)
        let start = front_count;
        for (slot, id) in all_slots.iter().skip(start).take(leftovers.len()).zip(leftovers.iter()) {
            fixed.insert(*slot, *id);
        }
        // collection at the very end, in order
        let tail: Vec<u32> = all_slots.iter().rev().take(keep.len()).copied().collect();
        let tail: Vec<u32> = tail.into_iter().rev().collect();
        for (slot, id) in tail.iter().zip(keep.iter()) {
            fixed.insert(*slot, *id);
        }

        self.layout = fixed;
        DedupeReport {
            collection: keep.len(),
            duplicates_moved: dupes.len(),
            ineligible_duplicates: leftovers.len(),
        }
    }

    /// Moves required to turn the real backpack into the planned one.
    pub fn diff(&self) -> Vec<crate::planner::Move> {
        let mut out = Vec::new();
        let desired = self.desired();
        for (slot, id) in &desired {
            if self.current.get(slot) != Some(id) {
                out.push(crate::planner::Move { item: *id, to: *slot });
            }
        }
        // items that were moved out of their slot get caught by their new slot above;
        // anything unplaced in the plan but present in the backpack returns to its slot
        out
    }

    /// Target map for the planner, plus a check that every item is accounted for.
    pub fn desired(&self) -> BTreeMap<u32, u64> {
        let mut d = self.layout.clone();
        if !self.empty_plan {
            return d;
        }
        // Everything that was never dragged in still has to live somewhere, or the apply
        // would delete it. They fill the free slots in their current order, so dropping an
        // item onto a slot someone else is using only disturbs the plan on Apply - the
        // editor shows exactly the one item that was moved.
        let placed: BTreeSet<u64> = d.values().copied().collect();
        // keep everyone who was never dragged in at their own slot when it is still free,
        // so an untouched empty plan produces no moves at all
        let mut homeless: Vec<u64> = Vec::new();
        for (slot, id) in &self.current {
            if placed.contains(id) {
                continue;
            }
            if d.contains_key(slot) {
                homeless.push(*id);
            } else {
                d.insert(*slot, *id);
            }
        }
        // the few whose slot got taken by a dropped item move to the first free slots
        let free_slots: Vec<u32> = (1..=self.slots).filter(|s| !d.contains_key(s)).collect();
        for (id, slot) in homeless.into_iter().zip(free_slots) {
            d.insert(slot, id);
        }
        d
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct DedupeReport {
    pub collection: usize,
    pub duplicates_moved: usize,
    pub ineligible_duplicates: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn item(id: u64, def: u32, class: &str, slot: &str, craftable: bool, tradable: bool) -> ItemView {
        ItemView {
            equipped: Vec::new(),
            is_new: false,
            paintkit: None,
            decal: None,
            pos: 0,
            id,
            defindex: def,
            name: format!("weapon{def}"),
            weapon: String::new(),
            quality: rules::QUALITY_UNIQUE,
            level: 1,
            slot: slot.to_string(),
            class: class.to_string(),
            kind: Kind::Weapon,
            halloween: false,
            craftable: Some(craftable),
            paintable: false,
            tradable: Some(tradable),
            marketable: Some(true),
            uses: 0,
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

    fn editor(items: Vec<ItemView>) -> Editor {
        let mut layout = BTreeMap::new();
        let mut by_id = HashMap::new();
        for (i, it) in items.into_iter().enumerate() {
            layout.insert(i as u32 + 1, it.id);
            by_id.insert(it.id, it);
        }
        Editor {
            slots: 300,
            current: layout.clone(),
            layout,
            items: by_id,
            selection: BTreeSet::new(),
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
    fn place_swaps_without_losing_items() {
        let mut e = editor(vec![item(1, 13, "scout", "primary", true, true), item(2, 18, "soldier", "primary", true, true)]);
        e.place(1, 2);
        assert_eq!(e.layout[&1], 2);
        assert_eq!(e.layout[&2], 1);
        assert_eq!(e.layout.len(), 2);
    }

    #[test]
    fn move_to_page_spills_forward() {
        let items: Vec<ItemView> = (1..=5)
            .map(|i| item(i, 13 + i as u32, "scout", "primary", true, true))
            .collect();
        let mut e = editor(items);
        e.select_where(|_| true);
        e.move_selection_to_page(3);
        assert_eq!(e.layout[&101], 1);
        assert_eq!(e.layout[&105], 5);
        assert!(!e.layout.contains_key(&1));
    }

    #[test]
    fn sort_selection_reorders_within_slots() {
        let mut e = editor(vec![
            item(1, 1, "soldier", "primary", true, true),
            item(2, 2, "scout", "primary", true, true),
            item(3, 3, "pyro", "melee", true, true),
        ]);
        e.select_where(|_| true);
        e.sort_selection(&[SortKey::ClassSlotName], false);
        assert_eq!(e.layout[&1], 2); // scout first
        assert_eq!(e.layout[&2], 1); // soldier
        assert_eq!(e.layout[&3], 3); // pyro melee
    }

    #[test]
    fn dedupe_keeps_one_copy_and_sends_duplicates_to_front() {
        let mut e = editor(vec![
            // three scatterguns: one uncraftable (keep), two craftable duplicates
            item(10, 13, "scout", "primary", false, true),
            item(11, 13, "scout", "primary", true, true),
            item(12, 13, "scout", "primary", true, true),
            // single bat
            item(20, 0, "scout", "melee", true, true),
            // a strange weapon must be untouched
            ItemView {
                equipped: Vec::new(),
                is_new: false,
                paintkit: None, quality: 11, ..item(30, 13, "scout", "primary", true, true) },
        ]);
        let report = e.dedupe_unique_weapons();

        assert_eq!(report.collection, 2, "scattergun + bat");
        assert_eq!(report.duplicates_moved, 2);

        // collection copy of the scattergun is the uncraftable one
        let keep_slot = *e.layout.iter().find(|(_, id)| **id == 10).unwrap().0;
        assert!(keep_slot > 250, "collection sits at the end");

        // duplicates are at the very front
        assert_eq!(e.layout[&1], 11);
        assert_eq!(e.layout[&2], 12);

        // the strange weapon is still present
        assert!(e.layout.values().any(|id| *id == 30));
        assert_eq!(e.layout.len(), 5);
    }

    #[test]
    fn diff_only_lists_moved_items() {
        let mut e = editor(vec![item(1, 13, "scout", "primary", true, true), item(2, 18, "soldier", "primary", true, true)]);
        e.place(1, 2);
        let d = e.diff();
        assert_eq!(d.len(), 2, "both items changed slot");
    }

    #[test]
    fn compact_pulls_every_item_to_the_front() {
        let mut e = editor(vec![
            item(10, 13, "scout", "primary", true, true),
            item(20, 18, "soldier", "primary", true, true),
            item(30, 13, "scout", "melee", true, true),
        ]);
        e.layout.clear();
        e.layout.insert(1, 10);
        e.layout.insert(5, 20);
        e.layout.insert(9, 30);
        assert_eq!(e.compact(), 3);
        assert_eq!(e.layout.get(&1), Some(&10));
        assert_eq!(e.layout.get(&2), Some(&20));
        assert_eq!(e.layout.get(&3), Some(&30));
        assert_eq!(e.layout.len(), 3);
    }

    #[test]
    fn sort_all_orders_the_whole_bag_without_a_selection() {
        let mut e = editor(vec![
            item(10, 13, "spy", "primary", true, true),
            item(20, 18, "scout", "secondary", true, true),
            item(30, 13, "scout", "primary", true, true),
        ]);
        assert!(e.selection.is_empty());
        e.sort_all(&[SortKey::ClassSlotName], false);
        // scout primary, scout secondary, then spy
        assert_eq!(e.layout.get(&1), Some(&30));
        assert_eq!(e.layout.get(&2), Some(&20));
        assert_eq!(e.layout.get(&3), Some(&10));
    }

    #[test]
    fn clicking_an_empty_slot_moves_the_selection_there() {
        let mut e = editor(vec![item(10, 13, "scout", "primary", true, true), item(20, 18, "soldier", "primary", true, true)]);
        e.select_only(10);
        // the user clicks slot 37, which is empty
        assert!(!e.layout.contains_key(&37));
        e.move_selection_to(37);
        assert_eq!(e.layout.get(&37), Some(&10), "the selected item must land on the clicked slot");
        assert_eq!(e.layout.get(&1), None, "its old slot must be vacated");
        assert!(e.is_dirty());
    }

    /// A drop on an occupied slot swaps: the moved item takes the slot and whoever was
    /// there takes the slot the moved item left. (Pushing the occupant forward one slot at
    /// a time cascaded through the whole bag - the "moves everything" bug.)
    #[test]
    fn moving_a_selection_onto_occupied_slots_swaps() {
        let mut e = editor(vec![
            item(10, 13, "scout", "primary", true, true),
            item(20, 18, "soldier", "primary", true, true),
            item(30, 13, "scout", "primary", true, true),
        ]);
        e.select_only(10);
        e.move_selection_to(2); // slot 2 is taken by item 20
        assert_eq!(e.layout.get(&2), Some(&10), "the moved item takes the slot");
        assert_eq!(e.layout.get(&1), Some(&20), "the occupant takes the vacated slot");
        assert_eq!(e.layout.get(&3), Some(&30), "nothing else moves");
        assert_eq!(e.layout.len(), 3, "no item may be lost");
        assert!(e.is_dirty());
    }

    fn editor_page(slot: u32) -> u32 {
        (slot - 1) / super::SLOTS_PER_PAGE + 1
    }

    #[test]
    fn multi_drop_at_page_edge_spills_to_next_page() {
        let mut e = editor((1..=50u64).map(|i| item(i, 200, "scout", "primary", true, true)).collect());
        e.slots = 300;
        e.overflow = crate::settings::MoveOverflow::Wrap; // this test is about spilling

        for id in 46..=50u64 {
            e.selection.insert(id);
        }
        let before = e.layout.len();
        e.move_selection_to(48);

        assert_eq!(e.layout.len(), before, "no item may be lost");
        for slot in 48..=52u32 {
            assert!(e.layout.contains_key(&slot), "slot {slot} should be filled by the spill");
        }
        assert_eq!(editor_page(51), 2, "slot 51 must be page 2");
    }

    /// Dropping three items on slots 1..3 puts them there; the three they displaced take
    /// the slots the moved items left. Nothing cascades past them.
    #[test]
    fn move_selection_swaps_with_the_occupants() {
        let mut e = editor((1..=10u64).map(|i| item(i, 200, "scout", "primary", true, true)).collect());
        e.slots = 300;
        for id in 8..=10u64 {
            e.selection.insert(id);
        }
        e.move_selection_to(1);

        assert_eq!(e.layout.len(), 10, "no item may be lost");
        assert_eq!(e.layout[&1], 8);
        assert_eq!(e.layout[&2], 9);
        assert_eq!(e.layout[&3], 10);
        assert_eq!(e.layout[&4], 4, "the rest stay where they were");
        assert_eq!(e.layout[&5], 5);
        assert_eq!(e.layout[&6], 6);
        assert_eq!(e.layout[&7], 7);
        assert_eq!(e.layout[&8], 1, "the displaced three land in the vacated slots");
        assert_eq!(e.layout[&9], 2);
        assert_eq!(e.layout[&10], 3);
    }

    /// The reported bug: filter CURRENT for refined metal, select the one at the very start
    /// and the one at the very end, drop them on the plan - and the whole backpack shifted.
    #[test]
    fn a_filtered_selection_spanning_the_bag_moves_only_itself() {
        let mut e = editor((1..=200u64).map(|i| item(i, 200, "scout", "primary", true, true)).collect());
        e.slots = 200;
        e.selection.clear();
        e.selection.insert(1);
        e.selection.insert(200);
        let before = e.layout.clone();
        e.move_selection_to(98);

        assert_eq!(e.layout.len(), 200, "the bag keeps every item");
        assert_eq!(e.layout[&98], 1, "first selected lands on the drop slot");
        assert_eq!(e.layout[&99], 200, "second follows it");
        // only the two displaced items and the two moved ones changed slot
        let changed = before
            .iter()
            .filter(|(slot, id)| e.layout.get(slot) != Some(id))
            .count();
        assert_eq!(changed, 4, "exactly four slots change, not the whole bag");
    }

    /// Every drop position, with a selection of every size, keeps the exact same item set.
    #[test]
    fn move_never_loses_or_duplicates_items() {
        for n in 1..=12u64 {
            for count in 1..=n {
                for start in [1u32, 2, 47, 48, 49, 50, 51, 99, 100, 149, 150] {
                    let mut e = editor(
                        (1..=n).map(|i| item(i, 200, "scout", "primary", true, true)).collect(),
                    );
                    e.slots = 150;
                    for hole in [5u32, 27, 60, 88, 120, 149] {
                        e.layout.remove(&hole);
                    }
                    let before: std::collections::BTreeSet<u64> =
                        e.layout.values().copied().collect();

                    let ids: Vec<u64> = e.layout.values().copied().take(count as usize).collect();
                    e.selection = ids.iter().copied().collect();
                    e.move_selection_to(start);

                    let after: std::collections::BTreeSet<u64> =
                        e.layout.values().copied().collect();
                    assert_eq!(before, after, "n={n} count={count} start={start}");
                    assert_eq!(e.layout.len(), before.len());
                }
            }
        }
    }

    /// Two items three slots apart must stay three slots apart when dragged to a new spot,
    /// not collapse into adjacent slots.
    #[test]
    fn multi_drag_keeps_the_relative_layout() {
        let mut e = editor((1..=40u64).map(|i| item(i, 200, "scout", "primary", true, true)).collect());
        e.slots = 300;
        // items 5 and 8 sit three slots apart; drag 5 (the anchor) to slot 20
        e.selection.insert(5);
        e.selection.insert(8);
        e.dragging = Some(5);
        e.move_selection_to(20);

        assert_eq!(e.layout.len(), 40, "no item may be lost");
        assert_eq!(e.layout.get(&20), Some(&5), "the dragged item lands on the drop slot");
        assert_eq!(e.layout.get(&23), Some(&8), "the other keeps its 3-slot offset");
        assert!(!e.layout.values().any(|id| *id == 5 && false));
    }

    /// Dropping that pair onto occupied slots still displaces, and still keeps the shape.
    #[test]
    fn multi_drag_keeps_the_layout_while_displacing() {
        let mut e = editor((1..=40u64).map(|i| item(i, 200, "scout", "primary", true, true)).collect());
        e.slots = 300;
        e.selection.insert(30);
        e.selection.insert(33); // three apart, from the far end of the bag
        e.dragging = Some(30);
        e.move_selection_to(2); // slots 2 and 5 are occupied

        assert_eq!(e.layout.len(), 40);
        assert_eq!(e.layout.get(&2), Some(&30));
        assert_eq!(e.layout.get(&5), Some(&33));
        // the two displaced occupants take the slots the moved items left (30 and 33),
        // and nothing else moves
        assert_eq!(e.layout.get(&30), Some(&2));
        assert_eq!(e.layout.get(&33), Some(&5));
        assert_eq!(e.layout.get(&3), Some(&3), "the run between them is untouched");
    }

    /// A move with no drag in progress (page buttons, move to end) starts the block at the
    /// requested slot, keeping the spacing from the earliest selected item.
    #[test]
    fn page_move_keeps_the_spacing_from_the_first_item() {
        let mut e = editor((1..=60u64).map(|i| item(i, 200, "scout", "primary", true, true)).collect());
        e.slots = 300;
        e.selection.insert(2);
        e.selection.insert(5);
        e.dragging = None;
        e.move_selection_to_page(3); // page 3 starts at slot 101
        assert_eq!(e.layout.get(&101), Some(&2));
        assert_eq!(e.layout.get(&104), Some(&5));
        assert_eq!(e.layout.len(), 60);
    }

    /// An empty plan must be a no-op: nothing in the layout means nothing to move, so the
    /// bag is untouched when you hit Apply.
    #[test]
    fn empty_plan_produces_no_moves_until_something_is_dragged_in() {
        let mut e = editor((1..=10u64).map(|i| item(i, 200, "scout", "primary", true, true)).collect());
        e.slots = 300;
        e.set_empty_plan(true);
        assert!(e.layout.is_empty(), "the planned bag must start blank");
        assert!(e.diff().is_empty(), "an untouched empty plan must move nothing");

        // drag item 5 into slot 20
        e.place(5, 20);
        let moves = e.diff();
        assert_eq!(moves.len(), 1, "only the dragged item moves: {moves:?}");
        assert_eq!(moves[0].item, 5);
        assert_eq!(moves[0].to, 20);
    }

    /// Dropping onto a slot that a not-yet-placed item still holds must move only the
    /// dragged item in the editor, and still keep the occupant in the plan (homed at apply).
    #[test]
    fn dropping_onto_a_held_slot_keeps_the_occupant() {
        let mut e = editor((1..=10u64).map(|i| item(i, 200, "scout", "primary", true, true)).collect());
        e.slots = 300;
        // item 9 sits in slot 9; drag item 5 (slot 5) onto slot 9
        e.set_empty_plan(true);
        e.place(5, 9);
        assert_eq!(e.layout.get(&9), Some(&5), "the dragged item takes the slot");
        assert_eq!(e.layout.len(), 1, "only the dragged item moves in the editor");
        let desired = e.desired();
        assert!(
            desired.values().any(|v| *v == 9),
            "the occupant is still homed somewhere at apply time: {desired:?}"
        );
    }

    /// Turning it back off restores the copy of the live bag.
    #[test]
    fn turning_empty_off_restores_the_copy() {
        let mut e = editor((1..=6u64).map(|i| item(i, 200, "scout", "primary", true, true)).collect());
        e.slots = 300;
        let copy = e.layout.clone();
        e.set_empty_plan(true);
        assert!(e.layout.is_empty());
        e.set_empty_plan(false);
        assert_eq!(e.layout, copy);
    }

    /// 12 items dropped on the last slot of a page: the block slides left so it stays on
    /// that page instead of cascading onto the next one.
    #[test]
    fn twelve_items_dropped_on_the_last_slot_stay_on_the_page() {
        let mut e = editor((1..=60u64).map(|i| item(i, 200, "scout", "primary", true, true)).collect());
        e.slots = 300;
        e.overflow = crate::settings::MoveOverflow::StayOnPage;
        e.selection = (1..=12).collect();
        e.dragging = Some(1);
        e.move_selection_to(50);
        assert_eq!(e.layout.get(&39), Some(&1), "the block starts 11 slots earlier");
        assert_eq!(e.layout.get(&50), Some(&12), "and ends on the drop slot");
        assert_eq!(e.layout.len(), 60, "nothing lost");
        // the twelve items that used to sit on 39..50 take the slots the block vacated
        assert_eq!(e.layout.get(&1), Some(&39), "the old occupants moved, not vanished");
    }

    /// Wrap mode keeps the old behaviour: the block continues on the next page.
    #[test]
    fn wrap_mode_spills_onto_the_next_page() {
        let mut e = editor((1..=60u64).map(|i| item(i, 200, "scout", "primary", true, true)).collect());
        e.slots = 300;
        e.overflow = crate::settings::MoveOverflow::Wrap;
        e.selection = (1..=12).collect();
        e.dragging = Some(1);
        e.move_selection_to(50);
        assert_eq!(e.layout.get(&50), Some(&1));
        assert_eq!(e.layout.get(&55), Some(&6), "six on page 1...");
        assert_eq!(e.layout.get(&56), Some(&7), "...the rest on page 2");
        assert_eq!(e.layout.len(), 60);
    }

    /// Revert mode: a move that cannot fit leaves the bag exactly as it was.
    #[test]
    fn revert_mode_refuses_a_move_that_does_not_fit() {
        let mut e = editor((1..=60u64).map(|i| item(i, 200, "scout", "primary", true, true)).collect());
        e.slots = 300;
        e.overflow = crate::settings::MoveOverflow::Revert;
        e.selection = (1..=12).collect();
        e.dragging = Some(1);
        let before = e.layout.clone();
        e.move_selection_to(295); // 295 + 11 > 300
        assert_eq!(e.layout, before, "a refused move must not touch the layout");
    }

    #[test]
    fn undo_and_redo_walk_the_edits() {
        let mut e = editor((1..=10u64).map(|i| item(i, 200, "scout", "primary", true, true)).collect());
        e.slots = 300;
        e.place(1, 20);
        assert_eq!(e.layout.get(&20), Some(&1));
        assert!(e.undo(), "the move must be undoable");
        assert_eq!(e.layout.get(&1), Some(&1), "item 1 is back where it started");
        assert_eq!(e.layout.get(&20), None);
        assert!(e.redo(), "and redoable");
        assert_eq!(e.layout.get(&20), Some(&1));
    }

    #[test]
    fn a_new_edit_clears_the_redo_stack() {
        let mut e = editor((1..=10u64).map(|i| item(i, 200, "scout", "primary", true, true)).collect());
        e.slots = 300;
        e.place(1, 20);
        e.undo();
        assert!(e.can_redo());
        e.place(2, 25); // a fresh edit
        assert!(!e.can_redo(), "redo history is dropped once you edit again");
    }

    /// CLEAR PLAN is undoable - the whole point of having it on a button you can spam.
    #[test]
    fn clear_plan_can_be_undone() {
        let mut e = editor((1..=10u64).map(|i| item(i, 200, "scout", "primary", true, true)).collect());
        e.slots = 300;
        let before = e.layout.clone();
        e.clear_plan();
        assert!(e.layout.is_empty() && e.empty_plan);
        assert!(e.undo());
        assert_eq!(e.layout, before, "ctrl+z restores the cleared layout");
    }

    /// Shift-range must work on CURRENT items that were never dragged into the plan - the
    /// empty-plan case, where `layout` has nothing in it.
    #[test]
    fn shift_range_covers_items_still_only_in_current() {
        let mut e = editor((1..=6u64).map(|i| item(i, 200, "scout", "primary", true, true)).collect());
        e.slots = 300;
        e.set_empty_plan(true);
        assert!(e.layout.is_empty());
        e.select_only(2);
        e.extend_to(5);
        let mut got: Vec<u64> = e.selection.iter().copied().collect();
        got.sort();
        assert_eq!(got, vec![2, 3, 4, 5], "range over the live bag: {got:?}");
    }

    /// Ctrl-click accumulates in empty-plan mode too.
    #[test]
    fn toggling_accumulates_without_a_plan() {
        let mut e = editor((1..=6u64).map(|i| item(i, 200, "scout", "primary", true, true)).collect());
        e.slots = 300;
        e.set_empty_plan(true);
        e.select_only(1);
        e.toggle(4);
        e.toggle(6);
        assert_eq!(e.selection.len(), 3);
        e.toggle(4);
        assert_eq!(e.selection.len(), 2, "clicking it again removes it");
    }

    /// Dragging an item from the plan back onto CURRENT puts it back where it lives.
    #[test]
    fn dropping_back_on_current_returns_the_item_home() {
        let mut e = editor((1..=6u64).map(|i| item(i, 200, "scout", "primary", true, true)).collect());
        e.slots = 300;
        e.set_empty_plan(true);
        e.place(2, 20);
        assert_eq!(e.layout.get(&20), Some(&2));
        e.return_to_live(&[2]);
        assert!(
            e.layout.is_empty(),
            "dropping back on CURRENT removes it from the plan: {:?}",
            e.layout
        );
    }

    /// In a full copy of the bag, whatever was planned for the live slot takes the slot the
    /// dragged item just left, so nothing is lost.
    #[test]
    fn returning_to_live_keeps_the_occupant_in_the_plan() {
        let mut e = editor((1..=6u64).map(|i| item(i, 200, "scout", "primary", true, true)).collect());
        e.slots = 300;
        e.place(2, 20); // swaps 2 with whatever sits in 20 (nothing there: items are 1..6)
        e.place(5, 2); // now slot 2 holds item 5, slot 5 empty
        assert_eq!(e.layout.get(&2), Some(&5));
        e.return_to_live(&[2]);
        assert_eq!(e.layout.get(&2), Some(&2), "item 2 goes home");
        assert!(
            e.layout.values().any(|v| *v == 5),
            "the occupant moved to the slot item 2 vacated: {:?}",
            e.layout
        );
        assert_eq!(e.layout.len(), 6, "nothing lost");
    }

    /// Dragging a spaced-out selection out of CURRENT must keep the gaps when it lands in
    /// the plan (slots 1, 3, 5 -> 20, 22, 24), not pack them together.
    #[test]
    fn gaps_survive_a_drag_out_of_current() {
        let mut e = editor((1..=10u64).map(|i| item(i, 200, "scout", "primary", true, true)).collect());
        e.slots = 300;
        e.set_empty_plan(true);
        e.selection = [1u64, 3, 5].iter().copied().collect();
        e.selection.insert(1);
        e.anchor = Some(1);
        e.dragging = Some(1);
        e.move_selection_to(20);
        assert_eq!(e.layout.get(&20), Some(&1), "{:?}", e.layout);
        assert_eq!(e.layout.get(&22), Some(&3), "gap kept: {:?}", e.layout);
        assert_eq!(e.layout.get(&24), Some(&5), "gap kept: {:?}", e.layout);
        assert_eq!(e.layout.len(), 3);
    }

    /// Dropping a scattered selection on an EMPTY page must land it in the same geometry -
    /// 5 in row 1 and 2 at the end of row 5 stay that way.
    #[test]
    fn empty_page_drop_keeps_the_shape() {
        let mut e = editor((1..=60u64).map(|i| item(i, 200, "scout", "primary", true, true)).collect());
        e.slots = 600;
        e.set_empty_plan(true);
        e.selection = [1u64, 2, 3, 4, 5, 46, 47].into_iter().collect();
        e.anchor = Some(1);
        assert!(e.move_selection_to_page_gap(2), "page 2 is empty");
        // page 2 starts at 51: the same slots as they sat in page 1, shifted by 50
        for (want_src, want_dst) in [(1u32, 51u32), (2, 52), (3, 53), (4, 54), (5, 55), (46, 96), (47, 97)] {
            assert_eq!(
                e.layout.get(&want_dst),
                Some(&(want_src as u64)),
                "slot {want_src} should be at {want_dst}: {:?}",
                e.layout
            );
        }
        assert_eq!(e.layout.len(), 7);
    }

    /// Same shape test for a plain drop onto a cell (not the page tab).
    #[test]
    fn grid_drop_keeps_the_shape_of_a_scattered_selection() {
        let mut e = editor((1..=60u64).map(|i| item(i, 200, "scout", "primary", true, true)).collect());
        e.slots = 600;
        e.set_empty_plan(true);
        e.selection = [1u64, 2, 3, 4, 5, 46, 47].into_iter().collect();
        e.anchor = Some(1);
        e.move_selection_to(51);
        for (src, dst) in [(1u64, 51u32), (2, 52), (3, 53), (4, 54), (5, 55), (46, 96), (47, 97)] {
            assert_eq!(e.layout.get(&dst), Some(&src), "slot {src} -> {dst}: {:?}", e.layout);
        }
        assert_eq!(e.layout.len(), 7);
    }

    /// With the "remember layout" tick off the same scattered selection packs tightly.
    #[test]
    fn remember_layout_off_packs_the_selection() {
        let mut e = editor((1..=60u64).map(|i| item(i, 200, "scout", "primary", true, true)).collect());
        e.slots = 600;
        e.set_empty_plan(true);
        e.remember_layout = false;
        e.selection = [1u64, 2, 3, 4, 5, 46, 47].into_iter().collect();
        e.anchor = Some(1);
        e.move_selection_to(51);
        for (i, id) in [1u64, 2, 3, 4, 5, 46, 47].iter().enumerate() {
            let slot = 51 + i as u32;
            assert_eq!(e.layout.get(&slot), Some(id), "packed at {slot}: {:?}", e.layout);
        }
        assert_eq!(e.layout.len(), 7);
    }

    /// Grabbing the SECOND half of a scattered group must still keep the whole shape:
    /// the anchor follows the cursor and the items above it go above the drop slot.
    #[test]
    fn grabbing_a_lower_item_keeps_the_shape() {
        let mut e = editor((1..=60u64).map(|i| item(i, 200, "scout", "primary", true, true)).collect());
        e.slots = 600;
        e.set_empty_plan(true);
        e.selection = [1u64, 2, 3, 4, 5, 46, 47].into_iter().collect();
        // grab the item in the last row, drop it on slot 71
        e.dragging = Some(46);
        e.move_selection_to(71);
        // 46 lands on 71, so 1..5 sit 45 slots earlier: 26..30, and 47 on 72
        for (id, want) in [(1u64, 26u32), (2, 27), (3, 28), (4, 29), (5, 30), (46, 71), (47, 72)] {
            assert_eq!(e.layout.get(&want), Some(&id), "id {id} at {want}: {:?}", e.layout);
        }
        assert_eq!(e.layout.len(), 7);
    }

    /// A selection gathered by the filter can span the whole bag. Moving it must pack the
    /// items instead of dragging everything in between into the plan.
    #[test]
    fn a_selection_spanning_the_bag_packs_instead_of_carrying_everything() {
        let mut e = editor((1..=200u64).map(|i| item(i, 200, "scout", "primary", true, true)).collect());
        e.slots = 600;
        e.set_empty_plan(true);
        // two items 250 slots apart, as a search would gather them
        e.selection = [7u64, 260].into_iter().collect();
        e.anchor = Some(7);
        e.dragging = Some(7);
        e.move_selection_to(5);
        assert_eq!(e.layout.get(&5), Some(&7), "{:?}", e.layout);
        assert_eq!(e.layout.get(&6), Some(&260), "packed next to it: {:?}", e.layout);
        assert_eq!(e.layout.len(), 2, "nothing else was moved: {:?}", e.layout);
    }

    /// The reported bug: with a filter on, an item is shown, then shift-clicked further down -
    /// the hidden items in between were selected and moved without ever looking selected.
    #[test]
    fn a_shift_range_skips_items_the_filter_hides() {
        let mut e = editor((1..=10u64).map(|i| item(i, 200, "scout", "primary", true, true)).collect());
        e.select_only(1);
        // pretend the filter is showing only the odd slots
        let visible: std::collections::HashSet<u64> = (1..=10u64).filter(|i| i % 2 == 1).collect();
        e.extend_to_visible(7, Some(&visible));
        let mut got: Vec<u64> = e.selection.iter().copied().collect();
        got.sort();
        assert_eq!(got, vec![1, 3, 5, 7], "only the visible ones in the range");
        assert!(!e.selection.contains(&2) && !e.selection.contains(&6));
    }

    /// Without a filter the range still takes everything between the two clicks.
    #[test]
    fn a_shift_range_without_a_filter_takes_the_whole_span() {
        let mut e = editor((1..=10u64).map(|i| item(i, 200, "scout", "primary", true, true)).collect());
        e.select_only(1);
        e.extend_to(5);
        let mut got: Vec<u64> = e.selection.iter().copied().collect();
        got.sort();
        assert_eq!(got, vec![1, 2, 3, 4, 5]);
    }

    /// The reported case: a block that fills pages 6-11 dragged forward by exactly one page
    /// inside a full plan. Only the items at the far end of the target range are displaced,
    /// and they take the slots the block vacated - in order, nothing invented, nothing lost.
    #[test]
    fn a_multi_page_block_shifts_one_page_and_swaps_with_the_tail() {
        let mut e = editor((1..=600u64).map(|i| item(i, 200, "scout", "primary", true, true)).collect());
        e.slots = 600;
        e.overflow = crate::settings::MoveOverflow::Wrap;
        e.selection = (251..=550u64).collect();
        e.dragging = Some(251);
        e.move_selection_to(301);

        assert_eq!(e.layout.len(), 600, "nothing lost, nothing duplicated");
        let mut seen: Vec<u64> = e.layout.values().copied().collect();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), 600, "every id appears exactly once");

        // the block itself simply moved one page forward
        for offset in 0..300u32 {
            assert_eq!(e.layout.get(&(301 + offset)).copied(), Some(u64::from(251 + offset)), "slot {offset}");
        }
        // what it landed on (551..600) took the vacated head of the block, in order
        for offset in 0..50u32 {
            assert_eq!(e.layout.get(&(251 + offset)).copied(), Some(u64::from(551 + offset)), "tail slot {offset}");
        }
        // everything before the block never moved
        for slot in 1..=250u32 {
            assert_eq!(e.layout.get(&slot).copied(), Some(u64::from(slot)), "slot {slot} must not move");
        }
    }

    /// Second report: items dragged out of CURRENT onto a plan whose target slots are taken.
    /// The items have no plan slot to vacate, so nothing unselected may be displaced - they
    /// used to be dumped into whatever was free, which looked like crates teleporting into
    /// the empty pages.
    #[test]
    fn arriving_items_fill_free_space_and_leave_the_occupants_alone() {
        let mut e = editor((1001..=1004u64).map(|i| item(i, 205, "scout", "primary", true, true)).collect());
        e.slots = 600;
        // the plan holds only those four, on the first slots of page 2
        e.layout.clear();
        for (n, id) in (1001..=1004u64).enumerate() {
            e.layout.insert(51 + n as u32, id);
        }
        // ten items still sitting in CURRENT, so they have no planned position
        e.current = (1..=10u64).map(|i| (i as u32, i)).collect();
        e.items.clear();
        for (slot, id) in e.current.clone() {
            e.items.insert(id, {
                let mut v = item(id, 205, "scout", "primary", true, true);
                v.pos = slot;
                v
            });
        }
        e.selection = (1..=10u64).collect();
        e.dragging = Some(1);
        e.move_selection_to(51);

        for (n, id) in (1001..=1004u64).enumerate() {
            assert_eq!(e.layout.get(&(51 + n as u32)), Some(&id), "the occupants must not move");
        }
        assert_eq!(e.layout.len(), 14, "four occupants plus ten arrivals");
        for id in 1..=10u64 {
            let slot = e.layout.iter().find(|(_, v)| **v == id).map(|(s, _)| *s);
            assert!(slot.is_some(), "item {id} was placed");
            assert!(!(51..=54).contains(&slot.unwrap()), "it went into free space, not on a crate");
        }
    }

    /// Side by side, the two bags are different coordinate spaces. A shift range must stay in
    /// the bag the anchor came from, or it sweeps everything in between in both.
    #[test]
    fn a_shift_range_stays_in_the_bag_it_started_in() {
        let mut e = editor((1..=20u64).map(|i| item(i, 205, "scout", "primary", true, true)).collect());
        e.slots = 600;
        // CURRENT holds its own copies, at the same slot numbers as the plan
        e.current = (1..=20u64).map(|i| (i as u32, 1000 + i)).collect();
        e.select_only(3);
        e.extend_to(7);

        let mut got: Vec<u64> = e.selection.iter().copied().collect();
        got.sort();
        assert_eq!(got, vec![3, 4, 5, 6, 7], "planned ids 3..7 only");
        assert!(!e.selection.iter().any(|id| *id >= 1000), "nothing from CURRENT");
    }

    /// Clicking in the other bag is a new selection, not a range across both.
    #[test]
    fn a_shift_click_in_the_other_bag_starts_over() {
        let mut e = editor((1..=20u64).map(|i| item(i, 205, "scout", "primary", true, true)).collect());
        e.slots = 600;
        e.current = (1..=20u64).map(|i| (i as u32, 1000 + i)).collect();
        e.select_only(3);
        e.extend_to(1005);

        assert_eq!(e.selection.len(), 1, "only the clicked item");
        assert!(e.selection.contains(&1005));
    }

    /// Pages 5-7 half full, moved back one page onto pages 4-6: the gaps must survive and
    /// every selected item must land exactly 50 slots earlier.
    #[test]
    fn a_gappy_block_moves_backwards_without_collapsing() {
        let mut e = editor((1..=300u64).map(|i| item(i, 205, "scout", "primary", true, true)).collect());
        e.slots = 600;
        e.overflow = crate::settings::MoveOverflow::Wrap;
        // leave real gaps: drop every third slot on pages 5-7 (201..350)
        let gone: Vec<u32> = (201..=350u32).filter(|s| s % 3 == 0).collect();
        for s in &gone {
            e.layout.remove(s);
        }
        let selected: Vec<(u32, u64)> = e
            .layout
            .iter()
            .filter(|(s, _)| (201..=350).contains(*s))
            .map(|(s, id)| (*s, *id))
            .collect();
        assert!(selected.len() > 50, "the block is big enough to matter");
        e.selection = selected.iter().map(|(_, id)| *id).collect();
        e.dragging = Some(selected[selected.len() / 2].1);
        e.move_selection_to(151);

        let first = selected.iter().map(|(s, _)| *s).min().unwrap();
        // the grabbed item sits on the drop slot and the block hangs off it
        let anchor_src = selected.iter().map(|(s, _)| *s).find(|s| e.dragging == Some(*s as u64)).unwrap_or(first);
        for (slot, id) in &selected {
            let want = 151i64 + (*slot as i64 - anchor_src as i64);
            assert!(want >= 1, "block stayed on the bag");
            assert_eq!(
                e.layout.get(&(want as u32)),
                Some(id),
                "slot {slot} should sit at {want}"
            );
        }
        let mut ids: Vec<u64> = e.layout.values().copied().collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), e.layout.len(), "no duplicates");
    }

}
