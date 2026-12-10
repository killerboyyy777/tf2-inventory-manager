//! Classification and the rule engine.
//!
//! Rules are data (`Condition` trees), not hardcoded branches: a user category is
//! just an ordered list of conditions. The default set below implements the layout
//! from the brief — crafting weapons first, weapons collection last.

use crate::inventory::Item;
use crate::schema::{ItemDef, Schema};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Weapon,
    Cosmetic,
    Crate,
    Tool,
    Other,
}

pub struct Classified<'a> {
    pub item: &'a Item,
    pub def: Option<&'a ItemDef>,
    pub kind: Kind,
    pub name: String,
    pub quality: u32,
    /// None = nothing in the data says either way, so the UI must not claim one
    pub craftable: Option<bool>,
    pub tradable: Option<bool>,
    /// marketable = tradable and not explicitly flagged unmarketable (2028 = 0)
    pub marketable: Option<bool>,
    pub reskin: bool,
    pub halloween: bool,
    pub achievement: bool,
    pub killstreak: u32,
    pub slot: String,
    pub classes: Vec<String>,
}

/// Attribute def indices, resolved from the schema rather than hardcoded.
pub struct AttrIds {
    pub cannot_trade: Option<u32>,
    pub cannot_craft: Option<u32>,
    pub always_tradable: Option<u32>,
    /// "tradable after date": value is a unix timestamp, tradeable once it has passed
    pub tradable_after: Option<u32>,
    /// "is marketable" (2028): 0 means the item can never be listed on the market
    pub marketable: Option<u32>,
    pub halloween_item: Option<u32>,
    pub killstreak_tier: Option<u32>,
    pub crate_series: Option<u32>,
    /// strange counters: kills on the item (214 + score type 292) and the three strange
    /// part slots (part defindex + count)
    pub kill_eater: Option<u32>,
    pub kill_eater_score: Option<u32>,
    /// (count attribute, score-type attribute) per strange part slot: "kill eater user N"
    /// holds the number, "kill eater user score type N" holds the part defindex - the same
    /// pattern as 214 (count) / 292 (what it counts)
    pub strange_parts: [(Option<u32>, Option<u32>); 3],
    /// Halloween spells are attributes 1004..1009; the names come from the schema
    pub spell_attrs: Vec<Option<u32>>,
}

impl AttrIds {
    pub fn from_schema(schema: &Schema) -> Self {
        AttrIds {
            cannot_trade: schema.attr("cannot trade"),
            // items_game names this "never craftable" (449). Asking for "cannot craft"
            // matched nothing, so every item used to come out craftable.
            cannot_craft: schema
                .attr("never craftable")
                .or_else(|| schema.attr("cannot craft")),
            always_tradable: schema.attr("always tradable"),
            tradable_after: schema.attr("tradable after date"),
            marketable: schema.attr("is marketable"),
            halloween_item: schema.attr("halloween item"),
            // from g-man-tf2's documented attribute list
            killstreak_tier: Some(2025),
            crate_series: Some(187),
            kill_eater: Some(214),
            kill_eater_score: Some(292),
            strange_parts: [(Some(379), Some(380)), (Some(381), Some(382)), (Some(383), Some(384))],
            // 1004 is "set item tint RGB" and is used by paint cans, not spells
            spell_attrs: vec![Some(1005), Some(1006), Some(1007), Some(1008), Some(1009)],
        }
    }
}

pub fn attr_value(item: &Item, index: Option<u32>) -> Option<u32> {
    let idx = index?;
    item.attributes.iter().find(|(i, _)| *i == idx).map(|(_, v)| *v)
}

fn has_attr(item: &Item, index: Option<u32>) -> bool {
    attr_value(item, index).map(|v| v != 0).unwrap_or(false)
}

pub const QUALITY_UNIQUE: u32 = 6;
pub const QUALITY_STRANGE: u32 = 11;
pub const QUALITY_DECORATED: u32 = 15;

pub fn classify<'a>(item: &'a Item, schema: &'a Schema, attrs: &AttrIds) -> Classified<'a> {
    let def = schema.get(item.def_index);
    // A crate series attribute (187) is the reliable signal — war paint cases carry
    // no item_class at all, so schema flags alone miss them.
    let is_crate_item = attr_value(item, attrs.crate_series).is_some();
    let kind = if is_crate_item {
        Kind::Crate
    } else {
        match def {
            Some(d) if d.is_weapon() => Kind::Weapon,
            Some(d) if d.is_cosetmetic_safe() => Kind::Cosmetic,
            Some(d) if d.is_crate() => Kind::Crate,
            Some(d) if d.is_tool() => Kind::Tool,
            _ => Kind::Other,
        }
    };

    // Attribute lookups have to see the definition's own `static_attrs` - "cannot trade" 1,
    // "never craftable" 1 and "is marketable" 0 are baked into the def, so the GC never
    // repeats them per item. That is how the Soul Gargoyle gets its Not Tradable tag.
    let attr = |index: Option<u32>| -> Option<u32> {
        let index = index?;
        item.attributes
            .iter()
            .find(|(a, _)| *a == index)
            .map(|(_, v)| *v)
            .or_else(|| def.and_then(|d| d.static_attrs.get(&index).copied()))
    };
    let flagged = |index: Option<u32>| attr(index).is_some_and(|v| v != 0);

    let locked_quality = matches!(item.quality, 8 | 9 | 10);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let waiting_to_trade = attr(attrs.tradable_after)
        .map(|t| t as i64 > now)
        .unwrap_or(false);
    let tradable = if flagged(attrs.always_tradable) {
        Some(true)
    } else if flagged(attrs.cannot_trade) || waiting_to_trade || locked_quality || item.origin == 1 {
        Some(false)
    } else if attr(attrs.cannot_trade).is_some() || attr(attrs.tradable_after).is_some() {
        // a cleared flag ("cannot trade" 0) is evidence of the opposite
        Some(true)
    } else {
        // nothing says either way - the community inventory fills this in when it can
        None
    };

    // Craftable: a recipe, none of the "never craftable" signals, and not a crate. Crates
    // carry craft_class "supply_crate" from the schema but cannot be crafted.
    let has_recipe = def
        .map(|d| {
            let class = d.craft_class.to_ascii_lowercase();
            let material = d.craft_material_type.to_ascii_lowercase();
            let is_crate = class.contains("crate") || material.contains("crate");
            !is_crate && (!class.is_empty() || !material.is_empty())
        })
        .unwrap_or(false);
    let crate_like = def.map(|d| {
        let class = d.craft_class.to_ascii_lowercase();
        let material = d.craft_material_type.to_ascii_lowercase();
        class.contains("crate") || material.contains("crate")
    }).unwrap_or(false);
    let no_craft_prefab = def
        .map(|d| d.prefabs.iter().any(|p| p.eq_ignore_ascii_case("no_craft")))
        .unwrap_or(false);
    let craftable = if no_craft_prefab || crate_like || flagged(attrs.cannot_craft) {
        Some(false)
    } else if def.is_none() {
        None
    } else if has_recipe {
        Some(true)
    } else {
        // The game treats an item as craftable when no "cannot craft" signal exists,
        // even if it has no recipe of its own. Crates were handled above.
        Some(true)
    };

    // Marketable is its own tag: 1 says yes, 0 says no, absent says nothing - except that a
    // non-tradable item can never be sold, which Steam states as "Not Marketable" too.
    let marketable = if tradable == Some(false) {
        Some(false)
    } else {
        match attr(attrs.marketable) {
            Some(v) => Some(v != 0),
            None => None,
        }
    };

    let halloween = def.map(|d| d.is_halloween_only()).unwrap_or(false)
        || has_attr(item, attrs.halloween_item);

    Classified {
        item,
        def,
        kind,
        name: def
            .map(|d| schema.display(d))
            .unwrap_or_else(|| format!("#{}", item.def_index)),
        quality: item.quality,
        craftable,
        tradable,
        marketable,
        // NOTE: items_game's `base_item_name` is a weapon-family name (weapon_bonk has
        // "Bonk! Atomic Punch"), not a reskin marker — using it marked stock weapons as
        // reskins. There is no reliable schema flag for "reskin"; it needs an explicit
        // defindex list, so it stays false and rules should use Defindex overrides.
        reskin: false,
        halloween,
        achievement: item.origin == 1,
        killstreak: attr_value(item, attrs.killstreak_tier).unwrap_or(0),
        slot: def.map(|d| d.slot_label().to_string()).unwrap_or_default(),
        classes: def.map(|d| d.classes().to_vec()).unwrap_or_default(),
    }
}

// `ItemDef::is_cosmetic` exists; this shim keeps the match arm readable.
trait CosemeticSafe {
    fn is_cosetmetic_safe(&self) -> bool;
}
impl CosemeticSafe for ItemDef {
    fn is_cosetmetic_safe(&self) -> bool {
        self.is_cosmetic()
    }
}

#[derive(Debug, Clone)]
pub enum Condition {
    Kind(Kind),
    Quality(u32),
    Craftable(bool),
    Tradable(bool),
    Reskin(bool),
    Halloween(bool),
    Achievement(bool),
    KillstreakMin(u32),
    Class(String),
    Slot(String),
    NameContains(String),
    /// Matches the schema item_class (substring, case-insensitive).
    ItemClass(String),
    Defindex(Vec<u32>),
    All(Vec<Condition>),
    Any(Vec<Condition>),
    Not(Box<Condition>),
}

impl Condition {
    pub fn matches(&self, c: &Classified) -> bool {
        match self {
            Condition::Kind(k) => c.kind == *k,
            Condition::Quality(q) => c.quality == *q,
            Condition::Craftable(v) => c.craftable == Some(*v),
            Condition::Tradable(v) => c.tradable == Some(*v),
            Condition::Reskin(v) => c.reskin == *v,
            Condition::Halloween(v) => c.halloween == *v,
            Condition::Achievement(v) => c.achievement == *v,
            Condition::KillstreakMin(t) => c.killstreak >= *t,
            Condition::Class(name) => c.classes.iter().any(|x| x.eq_ignore_ascii_case(name)),
            Condition::Slot(s) => c.slot.eq_ignore_ascii_case(s),
            Condition::NameContains(s) => c.name.to_lowercase().contains(&s.to_lowercase()),
            Condition::ItemClass(s) => c
                .def
                .map(|d| d.item_class.to_lowercase().contains(&s.to_lowercase()))
                .unwrap_or(false),
            Condition::Defindex(list) => list.contains(&c.item.def_index),
            Condition::All(list) => list.iter().all(|c2| c2.matches(c)),
            Condition::Any(list) => list.iter().any(|c2| c2.matches(c)),
            Condition::Not(inner) => !inner.matches(c),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Category {
    pub name: String,
    pub condition: Condition,
    /// Maximum number of items this category may claim. Overflow falls through to
    /// the next matching category — this is what lets page 1 hold crafting stock
    /// while the rest of the weapons join the collection.
    pub limit: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct RuleSet {
    pub categories: Vec<Category>,
}

impl RuleSet {
    /// Assign each classified item (in the order given) to a category index.
    /// `self.categories.len()` means "Unsorted".
    pub fn assign(&self, items: &[&Classified]) -> Vec<usize> {
        let mut counts = vec![0usize; self.categories.len()];
        items
            .iter()
            .map(|c| {
                for (i, cat) in self.categories.iter().enumerate() {
                    if !cat.condition.matches(c) {
                        continue;
                    }
                    if let Some(max) = cat.limit {
                        if counts[i] >= max {
                            continue;
                        }
                    }
                    counts[i] += 1;
                    return i;
                }
                self.categories.len()
            })
            .collect()
    }

    pub fn all_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.categories.iter().map(|c| c.name.clone()).collect();
        names.push("Unsorted".to_string());
        names
    }
}

/// The layout from the brief, expressed as ordered rules.
pub fn default_ruleset() -> RuleSet {
    let crafting = Condition::All(vec![
        Condition::Kind(Kind::Weapon),
        Condition::Quality(QUALITY_UNIQUE),
        Condition::Craftable(true),
        Condition::Tradable(true),
        Condition::Reskin(false),
        Condition::Achievement(false),
        Condition::Halloween(false),
    ]);

    RuleSet {
        categories: vec![
            // One page of crafting stock; the overflow becomes collection weapons.
            Category { name: "Crafting Weapons".into(), condition: crafting.clone(), limit: Some(50) },
            Category { name: "Halloween".into(), condition: Condition::Halloween(true), limit: None },
            Category {
                name: "Strange & Killstreak".into(),
                condition: Condition::Any(vec![
                    Condition::Quality(QUALITY_STRANGE),
                    Condition::KillstreakMin(1),
                ]),
                limit: None,
            },
            Category {
                name: "Warpaints".into(),
                condition: Condition::All(vec![
                    Condition::NameContains("war paint".into()),
                    Condition::Not(Box::new(Condition::Kind(Kind::Crate))),
                ]),
                limit: None,
            },
            Category { name: "Cosmetics".into(), condition: Condition::Kind(Kind::Cosmetic), limit: None },
            Category { name: "Achievement".into(), condition: Condition::Achievement(true), limit: None },
            Category { name: "Tokens".into(), condition: Condition::ItemClass("token".into()), limit: None },
            Category { name: "Currency".into(), condition: Condition::ItemClass("craft_item".into()), limit: None },
            Category {
                name: "Crates & Tools".into(),
                condition: Condition::Any(vec![Condition::Kind(Kind::Crate), Condition::Kind(Kind::Tool)]),
                limit: None,
            },
            Category { name: "Weapon Collection".into(), condition: crafting, limit: None },
        ],
    }
}

/// Class order from the brief: Scout … Spy, then all-class.
pub fn class_rank(classes: &[String]) -> u8 {
    const ORDER: [&str; 9] = [
        "scout", "soldier", "pyro", "demoman", "heavy", "engineer", "medic", "sniper", "spy",
    ];
    if classes.is_empty() {
        return 99;
    }
    classes
        .iter()
        .filter_map(|c| ORDER.iter().position(|o| o.eq_ignore_ascii_case(c)).map(|p| p as u8))
        .min()
        .unwrap_or(98)
}

pub fn slot_rank(slot: &str) -> u8 {
    match slot.to_ascii_lowercase().as_str() {
        "primary" => 1,
        "secondary" => 2,
        "melee" => 3,
        "head" | "hat" => 4,
        "misc" => 5,
        _ => 9,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(def_index: u32, quality: u32, origin: u32, attrs: Vec<(u32, u32)>) -> Item {
        Item {
            equipped: Vec::new(),
            is_new: false,
            id: def_index as u64,
            position: def_index,
            inventory: 0,
            def_index,
            quality,
            level: 1,
            quantity: 1,
            flags: 0,
            origin,
            in_use: false,
            style: 0,
            custom_name: String::new(),
            custom_desc: String::new(),
            attributes: attrs,
        }
    }

    #[test]
    fn class_and_slot_ranking_follow_the_brief() {
        assert!(class_rank(&["scout".into()]) < class_rank(&["spy".into()]));
        assert!(class_rank(&["spy".into()]) < class_rank(&[]));
        assert!(slot_rank("primary") < slot_rank("secondary"));
        assert!(slot_rank("secondary") < slot_rank("melee"));
    }

    #[test]
    fn conditions_compose() {
        let mut schema = Schema {
            attribute_defs: Default::default(),
            collections: Default::default(),
            item_sets: Default::default(),
            loot_lists: Default::default(),
            particle_systems: Default::default(),
            paint_colors: Default::default(),
            item_levels: Default::default(),
            items: Default::default(),
            by_key: Default::default(),
            spell_by_attr: Default::default(),
            kill_eater_ranks: Vec::new(),
            score_types: Default::default(),
            attributes: Default::default(),
            qualities: Default::default(),
            tokens: Default::default(),
            paint_grades: Default::default(),
            paintkit_to_def: Default::default(),
        };
        // give the stub a weapon def so the recipe check has something to look at
        schema.items.insert(
            13,
            crate::schema::ItemDef {
                defindex: 13,
                craft_class: "weapon".into(),
                ..Default::default()
            },
        );
        let attrs = AttrIds { cannot_trade: Some(153), cannot_craft: Some(449), always_tradable: Some(195), tradable_after: Some(211), marketable: Some(2028), halloween_item: None, killstreak_tier: Some(2025), crate_series: None, kill_eater: None, kill_eater_score: None, strange_parts: [(None, None); 3], spell_attrs: Vec::new() };
        let it = item(13, QUALITY_UNIQUE, 0, vec![(2025, 2)]);
        let c = classify(&it, &schema, &attrs);
        assert!(Condition::All(vec![Condition::Quality(QUALITY_UNIQUE), Condition::Craftable(true)]).matches(&c));
        assert!(Condition::KillstreakMin(2).matches(&c));
        assert!(!Condition::KillstreakMin(3).matches(&c));
        assert!(Condition::Not(Box::new(Condition::Halloween(true))).matches(&c));
    }
    /// Giftapults and other gift items carry "cannot trade" (153) and "never craftable"
    /// (449). Both flags have to come out false.
    #[test]
    fn gift_items_are_neither_craftable_nor_tradable() {
        let schema = Schema {
            attribute_defs: Default::default(),
            collections: Default::default(),
            item_sets: Default::default(),
            loot_lists: Default::default(),
            particle_systems: Default::default(),
            paint_colors: Default::default(),
            item_levels: Default::default(),
            items: Default::default(),
            by_key: Default::default(),
            spell_by_attr: Default::default(),
            kill_eater_ranks: Vec::new(),
            score_types: Default::default(),
            attributes: Default::default(),
            qualities: Default::default(),
            tokens: Default::default(),
            paint_grades: Default::default(),
            paintkit_to_def: Default::default(),
        };
        let attrs = AttrIds {
            cannot_trade: Some(153),
            cannot_craft: Some(449),
            always_tradable: Some(195),
            tradable_after: Some(211),
            marketable: Some(2028),
            halloween_item: None,
            killstreak_tier: Some(2025),
            crate_series: Some(187),
            kill_eater: Some(214),
            kill_eater_score: Some(292),
            strange_parts: [(Some(379), Some(380)), (Some(381), Some(382)), (Some(383), Some(384))],
            // 1004 is "set item tint RGB" and is used by paint cans, not spells
            spell_attrs: vec![Some(1005), Some(1006), Some(1007), Some(1008), Some(1009)],
        };
        let gift = item(570, 6, 0, vec![(153, 1), (449, 1)]);
        let c = classify(&gift, &schema, &attrs);
        assert_eq!(c.craftable, Some(false), "giftapult is never craftable");
        assert_eq!(c.tradable, Some(false), "giftapult cannot be traded");

        // a plain unique weapon with no flags is both
        // no schema def in this stub, so no recipe: not craftable, but still tradable
        let plain = item(205, 6, 0, vec![]);
        let c = classify(&plain, &schema, &attrs);
        assert_eq!(c.craftable, None, "nothing known about a def-less stub item");
        // nothing on a bare stub item says tradable either way, so no claim is made
        assert_eq!(c.tradable, None);
    }

    /// "tradable after date" (211) holds a unix timestamp: future means not yet tradable.
    #[test]
    fn tradable_after_date_gates_trading() {
        let schema = Schema {
            attribute_defs: Default::default(),
            collections: Default::default(),
            item_sets: Default::default(),
            loot_lists: Default::default(),
            particle_systems: Default::default(),
            paint_colors: Default::default(),
            item_levels: Default::default(),
            items: Default::default(),
            by_key: Default::default(),
            spell_by_attr: Default::default(),
            kill_eater_ranks: Vec::new(),
            score_types: Default::default(),
            attributes: Default::default(),
            qualities: Default::default(),
            tokens: Default::default(),
            paint_grades: Default::default(),
            paintkit_to_def: Default::default(),
        };
        let attrs = AttrIds {
            cannot_trade: Some(153),
            cannot_craft: Some(449),
            always_tradable: Some(195),
            tradable_after: Some(211),
            marketable: Some(2028),
            halloween_item: None,
            killstreak_tier: Some(2025),
            crate_series: Some(187),
            kill_eater: Some(214),
            kill_eater_score: Some(292),
            strange_parts: [(Some(379), Some(380)), (Some(381), Some(382)), (Some(383), Some(384))],
            // 1004 is "set item tint RGB" and is used by paint cans, not spells
            spell_attrs: vec![Some(1005), Some(1006), Some(1007), Some(1008), Some(1009)],
        };
        let future = item(205, 6, 0, vec![(211, u32::MAX / 2)]);
        assert_eq!(classify(&future, &schema, &attrs).tradable, Some(false), "date is in the future");
        let past = item(205, 6, 0, vec![(211, 1000)]);
        assert_eq!(classify(&past, &schema, &attrs).tradable, Some(true), "date has passed");
    }

    /// End-to-end: the real items_game has to resolve these names to these ids, or every
    /// flag in the tooltip is guesswork.
    #[test]
    fn schema_resolves_the_trade_and_craft_attributes() {
        let Ok(schema) = crate::pipeline::load_cached_schema() else {
            return; // no cache on this machine
        };
        assert_eq!(schema.attr("cannot trade"), Some(153));
        assert_eq!(schema.attr("always tradable"), Some(195));
        assert_eq!(schema.attr("tradable after date"), Some(211));
        assert_eq!(
            schema.attr("never craftable"),
            Some(449),
            "craftability comes from \"never craftable\", not \"cannot craft\""
        );
    }

    /// Marketable needs a tradable item and no "is marketable = 0" veto; craftability is
    /// independent of both.
    #[test]
    fn marketable_tradable_craftable_are_separate_flags() {
        let schema = Schema {
            attribute_defs: Default::default(),
            collections: Default::default(),
            item_sets: Default::default(),
            loot_lists: Default::default(),
            particle_systems: Default::default(),
            paint_colors: Default::default(),
            item_levels: Default::default(),
            items: Default::default(),
            by_key: Default::default(),
            spell_by_attr: Default::default(),
            kill_eater_ranks: Vec::new(),
            score_types: Default::default(),
            attributes: Default::default(),
            qualities: Default::default(),
            tokens: Default::default(),
            paint_grades: Default::default(),
            paintkit_to_def: Default::default(),
        };
        let attrs = AttrIds {
            cannot_trade: Some(153),
            cannot_craft: Some(449),
            always_tradable: Some(195),
            tradable_after: Some(211),
            marketable: Some(2028),
            halloween_item: None,
            killstreak_tier: Some(2025),
            crate_series: Some(187),
            kill_eater: Some(214),
            kill_eater_score: Some(292),
            strange_parts: [(Some(379), Some(380)), (Some(381), Some(382)), (Some(383), Some(384))],
            spell_attrs: vec![Some(1009)],
        };

        // gift: untradable -> unmarketable, never craftable
        let gift = item(570, 6, 0, vec![(153, 1), (449, 1)]);
        let c = classify(&gift, &schema, &attrs);
        assert_eq!(c.tradable, Some(false));
        assert_eq!(c.marketable, Some(false));
        assert_eq!(c.craftable, Some(false), "449 is present");

        // tradable but explicitly unmarketable
        let locked = item(205, 6, 0, vec![(2028, 0)]);
        let c = classify(&locked, &schema, &attrs);
        // 2028 says nothing about trading, so no claim is made either way
        assert_eq!(c.tradable, None);
        assert_eq!(c.marketable, Some(false), "2028 = 0 vetoes the market");
        assert_eq!(c.craftable, None, "a stub schema knows no recipe");

        // a bare stub item carries no evidence at all, so no tag is invented for it
        let plain = item(205, 6, 0, vec![]);
        let c = classify(&plain, &schema, &attrs);
        assert_eq!(c.tradable, None);
        assert_eq!(c.marketable, None);
        assert_eq!(c.craftable, None, "no schema def, so nothing can be claimed");
    }

}
