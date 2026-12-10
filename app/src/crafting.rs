//! TF2 crafting recipes and the "convert weapons into as much refined as possible" flow.
//!
//! Recipe numbers are the keys in items_game.txt `"recipes"`; the GC craft message takes
//! the same index. All crafting is destructive, so every entry here ends up behind the
//! same confirmation/verification path as the other item actions.

use crate::actions::{Action, ActionReport, InventoryDiff};
use crate::pipeline::{ItemView, Plan};
use crate::rules::Kind;
use crate::session::Session;
use anyhow::Result;
use std::collections::BTreeMap;
use std::time::Duration;

pub const RECIPE_SCRAP: i16 = 3; // 2 weapons (same class) -> Scrap Metal
pub const RECIPE_RECLAIMED: i16 = 4; // 3 Scrap -> Reclaimed Metal
pub const RECIPE_REFINED: i16 = 5; // 3 Reclaimed -> Refined Metal
pub const RECIPE_HAT: i16 = 6; // 3 Refined -> random hat (premium)
pub const RECIPE_HAT_TOKEN: i16 = 10; // 4 Refined + class token -> class hat

pub const DEF_SCRAP: u32 = 5000;
pub const DEF_RECLAIMED: u32 = 5001;
pub const DEF_REFINED: u32 = 5002;

/// Cap one automatic run so a typo or a huge backpack cannot queue thousands of crafts.
pub const MAX_AUTO_CRAFTS: usize = 100;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CraftStep {
    pub recipe: i16,
    pub items: Vec<u64>,
    pub label: String,
}

impl CraftStep {
    pub fn action(&self) -> Action {
        Action::Craft {
            items: self.items.clone(),
            recipe: self.recipe,
        }
    }
}

fn craftable_weapons(plan: &Plan) -> Vec<&ItemView> {
    let mut items: Vec<&ItemView> = plan
        .items
        .iter()
        .filter(|i| {
            i.pos > 0
                && i.kind == Kind::Weapon
                && i.craftable == Some(true)
                && !i.name.to_lowercase().contains("halloween")
        })
        .collect();
    items.sort_by(|a, b| {
        a.class
            .cmp(&b.class)
            .then(a.slot.cmp(&b.slot))
            .then(a.defindex.cmp(&b.defindex))
            .then(a.id.cmp(&b.id))
    });
    items
}

/// Pair craftable weapons by class, exactly as the enabled 2-weapon recipe requires
/// (`all_same_class = 1` in items_game.txt). Leftovers of an odd count stay in the bag.
pub fn weapon_scrap_steps(plan: &Plan) -> Vec<CraftStep> {
    let mut groups: BTreeMap<String, Vec<&ItemView>> = BTreeMap::new();
    for item in craftable_weapons(plan) {
        let class = item.class.split('+').next().unwrap_or("").to_string();
        groups.entry(class).or_default().push(item);
    }
    let mut steps = Vec::new();
    for (class, items) in groups {
        for pair in items.chunks(2) {
            if pair.len() != 2 {
                continue;
            }
            steps.push(CraftStep {
                recipe: RECIPE_SCRAP,
                items: pair.iter().map(|i| i.id).collect(),
                label: format!("2 {} weapons -> Scrap Metal", if class.is_empty() { "any" } else { &class }),
            });
        }
    }
    steps
}

/// Group items of a given defindex into threes for the metal-upgrade recipes.
pub fn upgrade_steps(plan: &Plan, defindex: u32, recipe: i16, label: &str) -> Vec<CraftStep> {
    let mut ids: Vec<u64> = plan
        .items
        .iter()
        .filter(|i| i.defindex == defindex && i.craftable != Some(false))
        .map(|i| i.id)
        .collect();
    ids.sort_unstable();
    ids.chunks(3)
        .filter(|group| group.len() == 3)
        .map(|group| CraftStep {
            recipe,
            items: group.to_vec(),
            label: label.to_string(),
        })
        .collect()
}

/// A human-readable preview of the whole chain, for the confirmation dialog.
pub fn preview(plan: &Plan) -> Vec<String> {
    let mut lines = Vec::new();
    let scrap = weapon_scrap_steps(plan);
    let reclaimed = upgrade_steps(plan, DEF_SCRAP, RECIPE_RECLAIMED, "3 Scrap -> Reclaimed");
    let refined = upgrade_steps(plan, DEF_RECLAIMED, RECIPE_REFINED, "3 Reclaimed -> Refined");
    lines.push(format!("{} scrap craft(s) from weapon pairs", scrap.len()));
    lines.push(format!("{} reclaimed craft(s)", reclaimed.len()));
    lines.push(format!("{} refined craft(s)", refined.len()));
    let leftover = weapon_scrap_steps(plan)
        .iter()
        .map(|s| s.items.len())
        .sum::<usize>();
    let _ = leftover;
    lines
}

fn send_steps(session: &mut Session, steps: &[CraftStep]) -> Result<usize> {
    let mut sent = 0;
    for step in steps {
        crate::wire::send_action(&session.bridge, &step.action())?;
        sent += 1;
    }
    session.settle(Duration::from_millis(600), Duration::from_secs(8));
    session.refresh(Duration::from_secs(30))?;
    Ok(sent)
}

/// Execute tiers in order, rebuilding the plan after each one because the GC assigns
/// fresh item IDs to every output. Returns a short log and the number of crafts sent.
pub fn execute_auto_refined(session: &mut Session, plan: &Plan) -> Result<(String, usize)> {
    let before = session.inv.clone();
    let mut log = Vec::new();
    let mut total = 0;

    let steps = weapon_scrap_steps(plan);
    if !steps.is_empty() {
        let n = send_steps(session, &steps)?;
        total += n;
        log.push(format!("smelted {n} weapon pair(s) into Scrap Metal"));
    }

    let plan = crate::pipeline::build(session)?;
    let steps = upgrade_steps(&plan, DEF_SCRAP, RECIPE_RECLAIMED, "3 Scrap -> Reclaimed");
    if !steps.is_empty() {
        let n = send_steps(session, &steps)?;
        total += n;
        log.push(format!("combined {n} set(s) of 3 Scrap into Reclaimed"));
    }

    let plan = crate::pipeline::build(session)?;
    let steps = upgrade_steps(&plan, DEF_RECLAIMED, RECIPE_REFINED, "3 Reclaimed -> Refined");
    if !steps.is_empty() {
        let n = send_steps(session, &steps)?;
        total += n;
        log.push(format!("combined {n} set(s) of 3 Reclaimed into Refined"));
    }

    let plan = crate::pipeline::build(session)?;
    let refined_before = before.items.iter().filter(|i| i.def_index == DEF_REFINED).count();
    let refined_after = session.inv.items.iter().filter(|i| i.def_index == DEF_REFINED).count();
    log.push(format!(
        "Refined Metal: {refined_before} -> {refined_after} ({total} craft(s) sent)"
    ));
    if total == 0 {
        log.push("nothing craftable was available".into());
    }
    Ok((log.join("\n"), total))
}

/// Wrap a crafting log into the same report type the UI already displays.
pub fn report(
    description: &str,
    log: &str,
    before: &crate::inventory::Inventory,
    after: &crate::inventory::Inventory,
    names: &BTreeMap<u64, String>,
) -> ActionReport {
    let diff: InventoryDiff = crate::actions::diff_inventories(before, after, names);
    ActionReport {
        description: description.to_string(),
        responses: log.lines().map(str::to_string).collect(),
        diff: diff.clone(),
        status: if diff.is_empty() {
            "CRAFTING FINISHED, NO INVENTORY CHANGE OBSERVED".into()
        } else {
            "CRAFTING VERIFIED BY FRESH CACHE".into()
        },
        ok: !diff.is_empty(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(id: u64, defindex: u32, class: &str, kind: Kind, craftable: bool) -> ItemView {
        ItemView {
            equipped: Vec::new(),
            is_new: false,
            pos: (id % 100) as u32 + 1,
            id,
            defindex,
            name: format!("item{id}"),
            weapon: String::new(),
            quality: 6,
            level: 1,
            slot: "primary".into(),
            class: class.into(),
            kind,
            halloween: false,
            craftable: Some(craftable),
            paintable: false,
            tradable: Some(true),
            marketable: Some(true),
            uses: 0,
            info: Vec::new(),
            icon: String::new(),
            icon_url: String::new(),
            icon_url_alt: String::new(),
            desc: String::new(),
            grade: None,
            strange_rank: None,
            paintkit: None,
            wear: String::new(),
            decal: None,
        }
    }

    fn plan(items: Vec<ItemView>) -> Plan {
        Plan {
            paint_targets: Vec::new(),
            steam_id: 0,
            slots: 100,
            pages: 2,
            items,
            categories: Vec::new(),
            desired: BTreeMap::new(),
            moves: Vec::new(),
            notes: Vec::new(),
        }
    }

    #[test]
    fn pairs_weapons_only_within_a_class() {
        let p = plan(vec![
            view(1, 100, "scout", Kind::Weapon, true),
            view(2, 101, "scout", Kind::Weapon, true),
            view(3, 102, "soldier", Kind::Weapon, true),
            view(4, 5000, "all-class", Kind::Tool, true),
        ]);
        let steps = weapon_scrap_steps(&p);
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].items, vec![1, 2]);
        assert_eq!(steps[0].recipe, RECIPE_SCRAP);
    }

    #[test]
    fn skips_uncraftable_weapons() {
        let p = plan(vec![
            view(1, 100, "scout", Kind::Weapon, false),
            view(2, 101, "scout", Kind::Weapon, true),
        ]);
        assert!(weapon_scrap_steps(&p).is_empty());
    }

    #[test]
    fn groups_metal_in_threes() {
        let p = plan(vec![
            view(1, 5000, "all-class", Kind::Tool, true),
            view(2, 5000, "all-class", Kind::Tool, true),
            view(3, 5000, "all-class", Kind::Tool, true),
            view(4, 5000, "all-class", Kind::Tool, true),
        ]);
        let steps = upgrade_steps(&p, DEF_SCRAP, RECIPE_RECLAIMED, "reclaimed");
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].items.len(), 3);
    }
}
