//! Page layout engine.
//!
//! Turns ordered categories into concrete slots: page pins, keep-together, and
//! separator gaps. The GC only cares about final slot numbers, so this is pure
//! arithmetic that can be tested without a session.

use anyhow::{bail, Result};

pub const SLOTS_PER_PAGE: u32 = 50;

#[derive(Debug, Clone)]
pub struct CategoryInput {
    pub name: String,
    /// Item IDs in the order they should appear.
    pub items: Vec<u64>,
    /// Force the category to begin on this page (1-based). It never moves backwards.
    pub start_page: Option<u32>,
    /// Keep the category on one page if it fits there; move it whole to the next page otherwise.
    pub keep_together: bool,
    /// Empty slots to leave after the category (visual separation).
    pub trailing_gap: u32,
    /// An existing item to drop into the gap as a separator (never created or modified).
    pub separator: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement {
    pub item: u64,
    pub slot: u32,
}

#[derive(Debug, Clone)]
pub struct CategorySpan {
    pub name: String,
    pub start_page: u32,
    pub end_page: u32,
    pub count: usize,
}

#[derive(Debug, Clone)]
pub struct LayoutPlan {
    pub placements: Vec<Placement>,
    pub spans: Vec<CategorySpan>,
    pub slots_used: u32,
    pub pages_used: u32,
}

fn page_start(page: u32) -> u32 {
    (page.saturating_sub(1)) * SLOTS_PER_PAGE + 1
}

fn page_of(slot: u32) -> u32 {
    (slot.saturating_sub(1)) / SLOTS_PER_PAGE + 1
}

/// Build the layout. `total_slots` is the backpack capacity.
pub fn build(categories: &[CategoryInput], total_slots: u32) -> Result<LayoutPlan> {
    if total_slots == 0 {
        bail!("backpack has no slots");
    }
    let mut cursor: u32 = 1; // next free slot, 1-based
    let mut placements = Vec::new();
    let mut placed_items = std::collections::HashSet::new();
    let mut spans = Vec::new();

    for cat in categories {
        let count = cat.items.len();
        let mut start = cursor;

        // page pin: jump forward to that page, never backwards
        if let Some(page) = cat.start_page {
            let pinned = page_start(page);
            if pinned > start {
                start = pinned;
            }
        }

        // keep together: if the whole category does not fit in what's left of the
        // page it starts on, push it to the next page. A category larger than a page
        // can never fit, so don't try — let it flow.
        if cat.keep_together && count > 0 && (count as u32) <= SLOTS_PER_PAGE {
            let page_start_slot = page_start(page_of(start));
            let offset = start - page_start_slot; // items already used on this page
            let room = SLOTS_PER_PAGE.saturating_sub(offset);
            if (count as u32) > room {
                start = page_start(page_of(start) + 1);
            }
        }

        let start_page = page_of(start);
        let mut slot = start;

        for item in &cat.items {
            if slot > total_slots {
                bail!(
                    "layout does not fit: category {:?} overflows slot {} (backpack has {})",
                    cat.name,
                    slot,
                    total_slots
                );
            }
            placements.push(Placement { item: *item, slot });
            placed_items.insert(*item);
            slot += 1;
        }

        // separator or plain gap (never both). A separator that is already a category
        // member must not be placed twice - that would move the same item two slots.
        if let Some(sep) = cat.separator {
            if slot <= total_slots && placed_items.insert(sep) {
                placements.push(Placement { item: sep, slot });
            }
            slot += 1;
        } else {
            slot += cat.trailing_gap;
        }

        let end_page = page_of(slot.saturating_sub(1).max(start));

        // merge duplicate items (a separator may also appear in its own category)
        spans.push(CategorySpan {
            name: cat.name.clone(),
            start_page,
            end_page,
            count,
        });
        cursor = slot;
    }

    if cursor.saturating_sub(1) > total_slots {
        bail!("layout needs {} slots, backpack has {}", cursor - 1, total_slots);
    }

    Ok(LayoutPlan {
        slots_used: cursor.saturating_sub(1),
        pages_used: page_of(cursor.saturating_sub(1).max(1)),
        placements,
        spans,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cat(name: &str, ids: &[u64]) -> CategoryInput {
        CategoryInput {
            name: name.to_string(),
            items: ids.to_vec(),
            start_page: None,
            keep_together: true,
            trailing_gap: 0,
            separator: None,
        }
    }

    #[test]
    fn packs_sequentially() {
        let plan = build(&[cat("a", &[1, 2, 3])], 300).unwrap();
        assert_eq!(plan.slots_used, 3);
        assert_eq!(plan.placements[0], Placement { item: 1, slot: 1 });
        assert_eq!(plan.placements[2], Placement { item: 3, slot: 3 });
    }

    #[test]
    fn page_pin_jumps_forward() {
        let mut c = cat("pinned", &[1, 2]);
        c.start_page = Some(3);
        let plan = build(&[cat("first", &[9]), c], 300).unwrap();
        assert_eq!(plan.placements[1].slot, 101, "page 3 starts at slot 101");
    }

    #[test]
    fn keep_together_pushes_whole_category_to_next_page() {
        // 40 items fill page 1 to slot 40; a 20-item category cannot fit in 10
        let first: Vec<u64> = (1..=40).collect();
        let second: Vec<u64> = (100..120).collect();
        let plan = build(&[cat("first", &first), cat("second", &second)], 300).unwrap();
        let second_start = plan.placements[40].slot;
        assert_eq!(second_start, 51, "second category starts on page 2");
    }

    #[test]
    fn split_allowed_when_keep_together_is_off() {
        let first: Vec<u64> = (1..=40).collect();
        let second: Vec<u64> = (100..120).collect();
        let mut c = cat("second", &second);
        c.keep_together = false;
        let plan = build(&[cat("first", &first), c], 300).unwrap();
        assert_eq!(plan.placements[40].slot, 41, "allowed to continue on page 1");
    }

    #[test]
    fn separator_consumes_one_slot() {
        let mut c = cat("a", &[1, 2]);
        c.separator = Some(999);
        let plan = build(&[c, cat("b", &[3])], 300).unwrap();
        assert_eq!(plan.placements[2], Placement { item: 999, slot: 3 });
        assert_eq!(plan.placements[3], Placement { item: 3, slot: 4 });
    }

    #[test]
    fn overflow_is_rejected() {
        let many: Vec<u64> = (1..=60).collect();
        assert!(build(&[cat("big", &many)], 50).is_err());
    }

    #[test]
    fn three_page_weapon_collection_fits() {
        // 150 weapons = exactly three pages, pinned at page 3
        let weapons: Vec<u64> = (1..=150).collect();
        let mut c = cat("weapons", &weapons);
        c.start_page = Some(3);
        let plan = build(&[cat("fill", &(500..510).collect::<Vec<_>>()), c], 300).unwrap();
        assert_eq!(plan.placements.last().unwrap().slot, 250, "ends at the bottom of page 5");
        assert_eq!(plan.spans[1].start_page, 3);
        assert_eq!(plan.spans[1].end_page, 5);
    }
}
