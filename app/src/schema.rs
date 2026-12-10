//! TF2 item schema: items_game.txt parsing with **prefab inheritance resolved**.
//!
//! Defindex 13 (`TF_WEAPON_SCATTERGUN`) is a four-line stub in items_game.txt; its
//! `item_slot`, `used_by_classes` and `item_class` live in the `weapon_scattergun`
//! prefab. A classifier that skips prefab resolution sees an empty item — that is
//! the single most common way TF2 sorters misclassify things.

use crate::vdf::{self, Obj, Value};
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;

/// Tests and the CLI can ask for the schema from several threads at once. Without a
/// lock they all race to write the same tmp file and rename it, which used to leave a
/// truncated items_game.txt behind and fail `demo_covers_every_quality_across_80_pages`.
static SCHEMA_CACHE_LOCK: Mutex<()> = Mutex::new(());
static TMP_SEQ: AtomicU32 = AtomicU32::new(0);

#[derive(Debug, Clone, Default)]
pub struct ItemDef {
    pub defindex: u32,
    /// the raw items_game key ("44") — never a display name
    pub key: String,
    /// the schema `name` field, e.g. "TF_WEAPON_SCATTERGUN" (often a token)
    pub name: String,
    pub item_name: String,
    /// `propername` "1": `name` is the real name ("The Sandman"), not an internal label
    pub propername: bool,
    pub item_description: String,
    pub item_class: String,
    /// the words the game prints after the level ("Sniper Rifle", "Cosmetic")
    pub item_type_name: String,
    pub item_slot: String,
    pub item_quality: String,
    pub craft_class: String,
    pub craft_material_type: String,
    /// `static_attrs` on the definition (and inherited from its prefabs), keyed by attribute
    /// id: "cannot trade" 1, "never craftable" 1, "is marketable" 0 and friends. These are
    /// baked into every item made from the def, which is why the game shows them as tags
    /// even though the GC never sends them as per-item attributes.
    pub static_attrs: HashMap<u32, u32>,
    pub base_item_name: String,
    pub holiday_restriction: String,
    /// e.g. "backpack/weapons/c_models/c_scattergun" — the backpack icon path
    pub image_inventory: String,
    pub used_by_classes: Vec<String>,
    pub capabilities: Vec<String>,
    pub prefabs: Vec<String>,
    /// warpaint items carry `static_attrs.paintkit_proto_def_index`; the id indexes the
    /// paintkit table the GC ships in its schema overview (see `paintkit_name`).
    pub paintkit: Option<u32>,
}



/// Valve's localisation files mix UTF-8 bytes into UTF-16 strings, so "Ubersaw" arrives with
/// a double-encoded umlaut (the two UTF-8 bytes read as two characters). Re-read those bytes
/// as UTF-8 when they form a valid sequence.
fn repair_mojibake(text: &str) -> String {
    if !text.chars().any(|c| (0x80..=0xFF).contains(&(c as u32))) {
        return text.to_string();
    }
    let mut bytes = Vec::with_capacity(text.len());
    for c in text.chars() {
        let v = c as u32;
        if v > 0xFF {
            return text.to_string();
        }
        bytes.push(v as u8);
    }
    match std::str::from_utf8(&bytes) {
        Ok(fixed) if !fixed.is_empty() => fixed.to_string(),
        _ => text.to_string(),
    }
}


/// "Übersaw" -> "Ubersaw": strip accents so a localised token can be compared with the
/// ASCII label in items_game.
fn ascii_fold(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            'À'..='Å' | 'à'..='å' => 'A',
            'Æ' | 'æ' => 'A',
            'Ç' | 'ç' => 'C',
            'È'..='Ë' | 'è'..='ë' => 'E',
            'Ì'..='Ï' | 'ì'..='ï' => 'I',
            'Ñ' | 'ñ' => 'N',
            'Ò'..='Ö' | 'ò'..='ö' | 'Ø' | 'ø' => 'O',
            'Ù'..='Ü' | 'ù'..='ü' => 'U',
            'Ý' | 'ý' | 'ÿ' => 'Y',
            other => other,
        })
        .collect::<String>()
        .chars()
        .map(|c| if c.is_ascii() { c } else { '\0' })
        .collect::<String>()
        .replace('\0', "")
}

/// `paintkit_proto_def_index` -> warpaint name.
///
/// Valve does not ship this anywhere in the game files: `items_game.txt` has no
/// `paint_kits` block and `tf_english.txt` has no paintkit tokens (verified against this
/// install and against SteamTracking/GameTracking-TF2). The mapping comes from the
/// schema overview payload (`paintkits`), mirrored as a static table in
/// `assets/paintkits.json`, so "Paintkit 391" can be shown as "Smissmas Sweater".
pub fn paintkit_name(id: u32) -> Option<&'static str> {
    static TABLE: std::sync::OnceLock<std::collections::HashMap<String, String>> =
        std::sync::OnceLock::new();
    let table = TABLE.get_or_init(|| {
        serde_json::from_str::<std::collections::HashMap<String, String>>(include_str!(
            "../assets/paintkits.json"
        ))
        .unwrap_or_default()
    });
    table.get(&id.to_string()).map(|s| s.as_str())
}

impl ItemDef {
    /// Raw best-field name — no token resolution. Use `Schema::display` for the
    /// name a player sees in game.
    pub fn display_name(&self) -> &str {
        if !self.item_name.is_empty() {
            self.item_name.trim_start_matches('#')
        } else if !self.name.is_empty() {
            &self.name
        } else {
            &self.key
        }
    }

    pub fn is_weapon(&self) -> bool {
        self.item_class.starts_with("tf_weapon") || self.craft_class == "weapon"
    }

    pub fn is_cosmetic(&self) -> bool {
        // most wearables carry item_class "tf_wearable*", but a few defs only get
        // their slot from a prefab — fall back to the slot for those
        self.item_class.starts_with("tf_wearable")
            || (!self.is_weapon()
                && matches!(
                    self.item_slot.to_ascii_lowercase().as_str(),
                    "head" | "misc" | "hat"
                ))
    }

    pub fn is_tool(&self) -> bool {
        self.item_class == "tool" || self.item_class == "craft_item"
    }

    pub fn is_crate(&self) -> bool {
        self.item_class == "supply_crate" || self.item_class == "cosmetic_case"
    }

    pub fn is_halloween_only(&self) -> bool {
        self.holiday_restriction.to_ascii_lowercase().contains("halloween")
    }

    pub fn classes(&self) -> &[String] {
        &self.used_by_classes
    }

    pub fn class_label(&self) -> String {
        if self.used_by_classes.is_empty() {
            "all-class".to_string()
        } else {
            self.used_by_classes.join("+")
        }
    }

    pub fn slot_label(&self) -> &str {
        if self.item_slot.is_empty() {
            "-"
        } else {
            &self.item_slot
        }
    }

    pub fn can_craft_count(&self) -> bool {
        self.capabilities.iter().any(|c| c == "can_craft_count")
    }

    pub fn has_capability(&self, name: &str) -> bool {
        self.capabilities.iter().any(|c| c == name)
    }
}

pub struct Schema {
    /// "Paintkit 391" -> rarity key ("common", "uncommon", "rare", "mythical") from
    /// item_collections. War paint grades are only expressed this way: the paint defs carry
    /// no rarity of their own.
    pub(crate) paint_grades: std::collections::HashMap<String, String>,
    pub items: HashMap<u32, ItemDef>,
    /// items_game key -> defindex, so a prefab name ("weapon_flaregun") can be resolved
    pub by_key: HashMap<String, u32>,
    /// spell attribute id (1004-1009) -> the spell item that applies it, e.g. 1009 -> the
    /// "Halloween Spell: Exorcism" def. Built from each tool's `usage.attributes`.
    pub spell_by_attr: HashMap<u32, u32>,
    /// kill counts that promote a strange weapon, from `item_levels.KillEaterRank`, in rank
    /// order (10, 25, 45 ... 10000). Rank 0 is plain "Strange".
    pub kill_eater_ranks: Vec<u32>,
    /// strange part ids -> `kill_eater_score_types` type name ("KillEaterEventType_PlayersHit"),
    /// which turns attribute 380 into "Player Hits" instead of a bare number.
    pub score_types: HashMap<u32, String>,
    /// lowercase attribute name -> attribute def index (resolved from the schema)
    pub attributes: HashMap<String, u32>,
    /// quality name -> id
    pub qualities: HashMap<String, u32>,
    /// localization tokens (TF_Weapon_Scattergun -> "Scattergun")
    pub tokens: HashMap<String, String>,
    /// paintkit id -> the war paint item that carries it, built on first use. A decorated
    /// weapon only stores the paintkit id (attribute 834), so this is how it finds the
    /// paint's name, grade and artwork.
    pub(crate) paintkit_to_def: std::sync::OnceLock<HashMap<u32, u32>>,
}

impl Schema {
    pub fn from_text(text: &str) -> Result<Self> {
        let root = vdf::parse(text);
        let items_obj = vdf::get_obj(&root, "items").context("items_game has no 'items' block")?;

        // raw defindex -> (name, object) and prefab name -> object.
        // items_game.txt keeps shared prefabs in a separate "prefabs" block, so
        // both blocks have to feed the lookup or every prefab reference misses.
        let mut raw_by_index: HashMap<u32, (&str, &Obj)> = HashMap::new();
        let mut raw_by_name: HashMap<&str, &Obj> = HashMap::new();

        if let Some(prefabs_obj) = vdf::get_obj(&root, "prefabs") {
            for (key, value) in prefabs_obj {
                if let Value::Obj(obj) = value {
                    raw_by_name.insert(key.as_str(), obj);
                }
            }
        }

        for (key, value) in items_obj {
            let Value::Obj(obj) = value else { continue };
            raw_by_name.insert(key.as_str(), obj);
            if let Ok(idx) = key.parse::<u32>() {
                raw_by_index.insert(idx, (key.as_str(), obj));
            }
        }

        let mut attributes = HashMap::new();
        if let Some(attr_obj) = vdf::get_obj(&root, "attributes") {
            for (idx_str, value) in attr_obj {
                let Ok(idx) = idx_str.parse::<u32>() else { continue };
                if let Value::Obj(def) = value {
                    if let Some(name) = vdf::get_str(def, "name") {
                        attributes.insert(name.to_ascii_lowercase(), idx);
                    }
                    if let Some(class) = vdf::get_str(def, "attribute_class") {
                        attributes.entry(class.to_ascii_lowercase()).or_insert(idx);
                    }
                }
            }
        }

        let mut items = HashMap::with_capacity(raw_by_index.len());
        let mut by_key = HashMap::with_capacity(raw_by_index.len());
        for (idx, (name, obj)) in &raw_by_index {
            let mut seen = Vec::new();
            let resolved = resolve_item(*idx, name, obj, &raw_by_name, &attributes, &mut seen);
            items.insert(*idx, resolved);
            by_key.insert(name.to_string(), *idx);
        }

        let mut score_types: HashMap<u32, String> = HashMap::new();
        if let Some(types) = vdf::get_obj(&root, "kill_eater_score_types") {
            for (k, v) in types {
                let Ok(id) = k.parse::<u32>() else { continue };
                if let Some(name) = v.as_obj().and_then(|o| vdf::get_str(o, "type_name")) {
                    score_types.insert(id, name.to_string());
                }
            }
        }

        let mut kill_eater_ranks: Vec<u32> = Vec::new();
        if let Some(levels) = vdf::get_obj(&root, "item_levels") {
            if let Some(rank) = vdf::get_obj(levels, "KillEaterRank") {
                let mut pairs: Vec<(u32, u32)> = rank
                    .iter()
                    .filter_map(|(k, v)| {
                        let idx = k.parse::<u32>().ok()?;
                        let score = v
                            .as_obj()
                            .and_then(|o| vdf::get_str(o, "score"))
                            .and_then(|s| s.parse::<u32>().ok())?;
                        Some((idx, score))
                    })
                    .collect();
                pairs.sort_by_key(|(i, _)| *i);
                kill_eater_ranks = pairs.into_iter().map(|(_, s)| s).collect();
            }
        }

        // which spell item applies which attribute: each spell lists what it sets in
        // tool.usage.attributes, so invert that
        let mut spell_by_attr: HashMap<u32, u32> = HashMap::new();
        for (idx, (_, obj)) in &raw_by_index {
            let Some(tool) = vdf::get_obj(obj, "tool") else { continue };
            let Some(usage) = vdf::get_obj(tool, "usage") else { continue };
            let Some(attrs) = vdf::get_obj(usage, "attributes") else { continue };
            for (attr_name, _) in attrs {
                if let Some(id) = attributes.get(&attr_name.to_ascii_lowercase()) {
                    spell_by_attr.entry(*id).or_insert(*idx);
                }
            }
        }

        let mut qualities = HashMap::new();
        if let Some(q_obj) = vdf::get_obj(&root, "qualities") {
            for (name, value) in q_obj {
                let id = match value {
                    Value::Obj(inner) => vdf::get_str(inner, "value").and_then(|s| s.parse::<u32>().ok()),
                    Value::Str(s) => s.parse::<u32>().ok(),
                };
                if let Some(id) = id {
                    qualities.insert(name.clone(), id);
                }
            }
        }

        // War paint grades: item_collections groups paint defs under a rarity key.
        let mut paint_grades: HashMap<String, String> = HashMap::new();
        if let Some(collections) = vdf::get_obj(&root, "item_collections") {
            for (_, collection) in collections {
                let Value::Obj(collection) = collection else { continue };
                let Some(items_block) = vdf::get_obj(collection, "items") else { continue };
                for (rarity, bucket) in items_block {
                    let Value::Obj(bucket) = bucket else { continue };
                    for (item_name, _) in bucket {
                        // newer kits are stubs called "Paintkit 391"; the older ones are
                        // listed under their material name (powerhouse_stickybomblauncher_
                        // liquidasset). Both name the paint def, so keep every entry.
                        match paint_grades.get(item_name) {
                            // a name listed twice: keep the pick deterministic
                            Some(old) if old.as_str() < rarity.as_str() => {}
                            _ => {
                                paint_grades.insert(item_name.clone(), rarity.clone());
                            }
                        }
                    }
                }
            }
        }

        Ok(Schema {
            paint_grades,
            items,
            by_key,
            spell_by_attr,
            kill_eater_ranks,
            score_types,
            attributes,
            qualities,
            tokens: HashMap::new(),
            paintkit_to_def: std::sync::OnceLock::new(),
        })
    }


    /// War paint grade for a paint def: the rarity key from item_collections.
    pub fn paint_grade(&self, defindex: u32) -> Option<&str> {
        let def = self.items.get(&defindex)?;
        if let Some(g) = self.paint_grades.get(&def.name) {
            return Some(g.as_str());
        }
        // older kits are named after their material, not "Paintkit N", so fall back to the
        // id they carry
        def.paintkit.and_then(|pk| self.grade_for_paintkit_id(pk))
    }

    /// Grade from the paintkit id itself, which is how `item_collections` keys them.
    pub fn grade_for_paintkit_id(&self, paintkit: u32) -> Option<&str> {
        self.paint_grades
            .get(&format!("Paintkit {paintkit}"))
            .map(|s| s.as_str())
    }


    /// The war paint item defindex that carries `paintkit`, if the schema has one.
    pub fn warpaint_defindex(&self, paintkit: u32) -> Option<u32> {
        let map = self.paintkit_to_def.get_or_init(|| {
            let mut m = HashMap::new();
            for (defindex, def) in &self.items {
                if let Some(pk) = def.paintkit {
                    // several defs can share a kit (styles/qualities); the lowest wins
                    m.entry(pk).or_insert(*defindex);
                }
            }
            m
        });
        map.get(&paintkit).copied()
    }

    /// Grade of a paintkit id: through the war paint def that carries it, falling back to
    /// the "Paintkit N" stub name.
    pub fn paint_grade_for_paintkit(&self, paintkit: u32) -> Option<&str> {
        if let Some(def) = self.warpaint_defindex(paintkit).and_then(|d| self.items.get(&d)) {
            if let Some(g) = self.paint_grades.get(&def.name) {
                return Some(g.as_str());
            }
        }
        self.grade_for_paintkit_id(paintkit)
    }

    /// The in-game grade name for a rarity key ("mythical" -> "COMMANDO").
    pub fn paint_grade_name(&self, defindex: u32) -> Option<&'static str> {
        grade_name(self.paint_grade(defindex)?)
    }

    /// Load localization tokens from tf_english.txt (or any tf_<lang>.txt).
    /// Valve ships these as UTF-16LE with a BOM, not UTF-8.
    pub fn load_tokens(&mut self, path: &Path) -> Result<usize> {
        let bytes = std::fs::read(path)
            .with_context(|| format!("reading {}", path.display()))?;
        self.load_tokens_bytes(&bytes)
    }

    /// Tokens straight from bytes, so they can come out of the game's VPK when the .txt is
    /// not where we expect it (a Steam library on another drive, a standalone exe).
    pub fn load_tokens_bytes(&mut self, bytes: &[u8]) -> Result<usize> {
        let text = if bytes.starts_with(&[0xFF, 0xFE]) {
            let units: Vec<u16> = bytes[2..]
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            String::from_utf16_lossy(&units)
        } else if bytes.starts_with(&[0xFE, 0xFF]) {
            let units: Vec<u16> = bytes[2..]
                .chunks_exact(2)
                .map(|c| u16::from_be_bytes([c[0], c[1]]))
                .collect();
            String::from_utf16_lossy(&units)
        } else {
            String::from_utf8_lossy(&bytes).into_owned()
        };
        let root = vdf::parse(&text);
        let tokens_obj = vdf::get_obj(&root, "Tokens")
            .context("localization file has no Tokens block")?;
        let mut count = 0;
        for (key, value) in tokens_obj {
            if let Some(s) = value.as_str() {
                self.tokens.insert(key.clone(), repair_mojibake(s));
                count += 1;
            }
        }
        Ok(count)
    }

    /// Human-readable name: localization token if available, else the raw token.
    pub fn name_of(&self, def: &ItemDef) -> String {
        self.display(def)
    }

    /// The name a player sees in game: `item_name` token, then the schema `name`
    /// token, then a prettified key. Never a bare defindex — 531 defs in
    /// items_game carry no `item_name` at all, and returning the numeric key for
    /// them is what made page 3 and page 10 show "#<defindex>".
    /// The in-game name. Wrapper so every path gets the same cleanup: no item is called
    /// "Yeti_Head" in game, underscores are always whitespace.
    pub fn display(&self, def: &ItemDef) -> String {
        self.display_inner(def).replace('_', " ")
    }

    fn display_inner(&self, def: &ItemDef) -> String {
        // warpaints: items_game only knows "Paintkit 391"; the name lives in the
        // paintkit table and in game reads "<kit> War Paint".
        if let Some(id) = def.paintkit {
            if let Some(kit) = paintkit_name(id) {
                return format!("{kit} War Paint");
            }
        }
        // A `propername` def carries its real name in `name` ("The Sandman"), while its
        // item_name token is the generic base weapon ("Sandman"), so keep the name.
        let internal_label = def.name.contains("Achievement")
            || def.name.starts_with("Gift -")
            || def.name.starts_with("Craft Bar")
            || def.name.starts_with("Level ")
            || def.name.starts_with("TF_");
        if def.propername && !def.name.is_empty() && !internal_label {
            return def.name.clone();
        }
        if internal_label {
            // "Unique Achievement Flaregun" is Valve's label for the achievement copy of
            // "Flare Gun": take the name from the weapon prefab it inherits from
            for prefab in &def.prefabs {
                if let Some(idx) = self.by_key.get(prefab) {
                    if let Some(base) = self.items.get(idx) {
                        let name = self.display_inner(base);
                        if !name.is_empty() && !name.starts_with('#') {
                            return name;
                        }
                    }
                }
            }
        }
        // Otherwise the localised item_name is the name players see: "Refined Metal" for
        // the def Valve still calls "Craft Bar Level 3", and "Mann Co. Supply Crate Key"
        // for the one still called "Decoder Ring". Some tokens drop the leading "The"
        // that the game shows ("Crusader's Crossbow" vs "The Crusader's Crossbow"), so
        // put it back when the schema name is exactly that.
        if let Some(name) = self.token_or_text(&def.item_name) {
            // some defs token straight to Valve's internal label ("Unique Achievement
            // Flaregun") while `name` holds the real one ("The Flare Gun")
            let token_is_internal = name.contains("Achievement")
                || name.starts_with("Unique Achievement")
                || name.starts_with("Level ");
            let real_name_usable = !def.name.is_empty()
                && !def.name.starts_with('#')
                && !def.name.starts_with("TF_")
                && !def.name.starts_with("Upgradeable");
            if token_is_internal && real_name_usable {
                return def.name.clone();
            }
            if let Some(rest) = def.name.strip_prefix("The ") {
                if !name.starts_with("The ") {
                    // compare without diacritics: "The Ubersaw" vs the token "Übersaw"
                    if rest.eq_ignore_ascii_case(&name)
                        || rest.eq_ignore_ascii_case(&ascii_fold(&name))
                    {
                        return format!("The {name}");
                    }
                }
            }
            return name;
        }
        // Craft items never reach here without a name, but keep the old path as a belt and
        // braces for defs whose token is missing.
        if def.item_class == "craft_item" && !def.name.is_empty() {
            return def.name.clone();
        }
        // items_game's `name` is a literal display name whenever it is not a
        // localisation key - that is where "The Sandman" / "The Force-a-Nature"
        // come from. Token-shaped strings fall through to item_name.
        // Some defs carry an internal label as `name` ("Gift - 1 Player", which the game
        // calls Secret Saxton). Those fall through to the localised `item_name` instead.
        let literal = !def.name.is_empty()
            && !internal_label
            && !def.name.starts_with('#')
            && !def.name.starts_with("TF_")
            && !def.name.starts_with("Upgradeable");
        if literal {
            return def.name.replace('_', " ");
        }
        for raw in [&def.item_name, &def.name] {
            if let Some(name) = self.token_or_text(raw) {
                return name.replace('_', " ");
            }
        }
        format!("#{}", def.defindex)
    }

    /// The in-game description (`item_description` token), empty when the def
    /// has none.
    pub fn description(&self, def: &ItemDef) -> String {
        let key = def.item_description.trim().trim_start_matches('#');
        if key.is_empty() {
            return String::new();
        }
        // descriptions only ever come from the localisation file — a prettified
        // token here would be garbage, so unknown keys yield nothing
        self.tokens.get(key).cloned().unwrap_or_default()
    }

    fn token_or_text(&self, raw: &str) -> Option<String> {
        let raw = raw.trim();
        if raw.is_empty() {
            return None;
        }
        let mut key = raw.strip_prefix('#').unwrap_or(raw);
        if let Some(rest) = key.strip_prefix("Upgradeable ") {
            key = rest;
        }
        if let Some(name) = self.tokens.get(key) {
            return Some(name.clone());
        }
        // a bare number is the defindex we are trying to avoid
        if key.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        Some(prettify_token(key))
    }

    /// Load from disk, downloading once if absent.
    pub fn load_or_download(cache: &Path, url: &str) -> Result<Self> {
        // One writer at a time: parallel tests (and two CLI calls sharing a cache folder)
        // used to fight over the same .tmp file and install a truncated cache.
        let _guard = SCHEMA_CACHE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(schema) = Self::read_cache(cache) {
            return Ok(schema);
        }
        eprintln!("[schema] downloading {url}");
        let body = ureq::get(url)
            .call()
            .with_context(|| format!("GET {url}"))?
            .body_mut()
            .read_to_string()?;
        let schema = Self::from_text(&body).with_context(|| format!("parsing {url}"))?;
        if let Some(dir) = cache.parent() {
            std::fs::create_dir_all(dir).ok();
        }
        // Atomic and unique per caller: a kill mid-write must not leave a truncated
        // items_game.txt behind, and two processes must not share a temp path.
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = cache.with_extension(format!("txt.tmp.{}.{}", std::process::id(), seq));
        std::fs::write(&tmp, &body)
            .with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, cache)
            .with_context(|| format!("replacing {}", cache.display()))?;
        Ok(schema)
    }

    /// Parse a cached schema, or `None` when the file is missing or unparseable.
    ///
    /// A half-written cache is deleted so the next download starts clean; it is never
    /// allowed to become a permanent "delete the cache folder" bug.
    fn read_cache(cache: &Path) -> Option<Self> {
        if !cache.exists() {
            return None;
        }
        let text = match std::fs::read_to_string(cache) {
            Ok(t) => t,
            Err(err) => {
                eprintln!("[schema] cache unreadable ({err}), discarding");
                let _ = std::fs::remove_file(cache);
                return None;
            }
        };
        // The VDF parser is deliberately lenient, so a file cut off mid-object still
        // parses - it just yields a handful of defs instead of ten thousand. Judge the
        // cache by its contents, not by whether parsing "succeeded".
        const MIN_ITEM_DEFS: usize = 1000;
        match Self::from_text(&text) {
            Ok(schema) if schema.items.len() >= MIN_ITEM_DEFS => Some(schema),
            Ok(schema) => {
                eprintln!(
                    "[schema] cache holds only {} item definitions - truncated, discarding",
                    schema.items.len()
                );
                let _ = std::fs::remove_file(cache);
                None
            }
            Err(err) => {
                eprintln!("[schema] cache unreadable ({err:#}), discarding");
                let _ = std::fs::remove_file(cache);
                None
            }
        }
    }

    pub fn get(&self, defindex: u32) -> Option<&ItemDef> {
        self.items.get(&defindex)
    }

    /// Resolve an attribute def index by its schema name (e.g. "cannot craft").
    /// The words the game prints after the level, e.g. "Sniper Rifle".
    pub fn display_type(&self, def: &ItemDef) -> String {
        let raw = if def.item_type_name.is_empty() {
            def.item_class.as_str()
        } else {
            def.item_type_name.as_str()
        };
        self.token_or_text(raw)
            .unwrap_or_default()
            .replace('_', " ")
    }

    /// A raw localisation string, e.g. "Attrib_KillStreakEffect2008" -> "Hypno-Beam".
    pub fn token(&self, key: &str) -> Option<&String> {
        self.tokens.get(key)
    }

    /// The schema's own name for an attribute def index ("SPELL: Halloween death ghosts").
    pub fn attr_name(&self, index: u32) -> Option<String> {
        self.attributes
            .iter()
            .find(|(_, id)| **id == index)
            .map(|(name, _)| name.clone())
    }

    pub fn attr(&self, name: &str) -> Option<u32> {
        self.attributes.get(&name.to_ascii_lowercase()).copied()
    }

    /// The readable name of a strange part or score type: the type name maps to a
    /// `KillEaterEvent_*` token in the localisation ("Player Hits").
    pub fn score_type_name(&self, id: u32) -> Option<String> {
        let type_name = self.score_types.get(&id)?;
        let suffix = type_name
            .trim_start_matches("KillEaterEventType_")
            .trim_start_matches("KillEaterEvent_");
        for key in [format!("KillEaterEvent_{suffix}"), format!("KillEaterEventType_{suffix}")] {
            if let Some(v) = self.tokens.get(&key) {
                return Some(v.clone());
            }
            if let Some((_, v)) = self
                .tokens
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(&key))
            {
                return Some(v.clone());
            }
        }
        Some(suffix.replace('_', " "))
    }

    /// "Hale's Own" and friends: the name a strange weapon carries at this kill count.
    /// Rank names live in the localisation as `KillEaterRank<N>`.
    pub fn strange_rank(&self, kills: u32) -> Option<String> {
        if self.kill_eater_ranks.is_empty() {
            return None;
        }
        let mut rank = 0usize;
        for (i, need) in self.kill_eater_ranks.iter().enumerate() {
            if kills >= *need {
                rank = i + 1;
            } else {
                break;
            }
        }
        // the table has one more score row than there are rank names (its last row is the
        // top rank), so cap the index at the last name
        let rank = rank.min(self.kill_eater_ranks.len().saturating_sub(1));
        let key = format!("KillEaterRank{rank}");
        self.tokens.get(&key).cloned().or_else(|| {
            self.tokens
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(&key))
                .map(|(_, v)| v.clone())
        })
    }

    pub fn quality_name(&self, id: u32) -> String {
        self.qualities
            .iter()
            .find(|(_, v)| **v == id)
            .map(|(k, _)| k.clone())
            .unwrap_or_else(|| format!("q{id}"))
    }
}


/// War paint grade names.
///
/// The **keys are the schema's internal rarity buckets** (`legendary`, `ancient`), not the
/// names the game shows: TF2 labels those two tiers Assassin and Elite (the CS:GO ladder
/// calls them Legendary/Ancient, which is where the wrong labels came from).
pub fn grade_name(rarity: &str) -> Option<&'static str> {
    Some(match rarity {
        "common" => "CIVILIAN",
        "uncommon" => "FREELANCE",
        "rare" => "MERCENARY",
        "mythical" => "COMMANDO",
        "legendary" => "ASSASSIN",
        "ancient" => "ELITE",
        _ => return None,
    })
}

/// Rarity colours straight out of clientscheme.res (ItemRarity*).
pub fn grade_colour(rarity: &str) -> Option<(u8, u8, u8)> {
    Some(match rarity {
        "common" => (176, 195, 217),
        "uncommon" => (94, 152, 217),
        "rare" => (75, 105, 255),
        "mythical" => (136, 71, 255),
        "legendary" => (211, 44, 230),
        "ancient" => (235, 75, 75),
        _ => return None,
    })
}

fn resolve_item(
    defindex: u32,
    key: &str,
    raw: &Obj,
    all: &HashMap<&str, &Obj>,
    attrs: &HashMap<String, u32>,
    seen: &mut Vec<String>,
) -> ItemDef {
    if seen.len() > 16 || seen.iter().any(|s| s == key) {
        return ItemDef { defindex, key: key.to_string(), ..Default::default() };
    }
    seen.push(key.to_string());

    let mut def = ItemDef { defindex, key: key.to_string(), ..Default::default() };

    // apply prefabs first (later prefabs override earlier ones).
    // A single `prefab` value can hold several space-separated names
    // ("weapon_rocketlauncher paintkit_base"), and each prefab gets its OWN
    // cycle stack: a shared ancestor must not make a sibling prefab resolve to
    // nothing, which is how cosmetics ended up with no item_class.
    for prefab in vdf::get_all(raw, "prefab") {
        if let Some(pname) = prefab.as_str() {
            for name in pname.split_whitespace() {
                let Some(parent) = all.get(name) else { continue };
                let mut branch = seen.clone();
                let parent_def = resolve_item(0, name, parent, all, attrs, &mut branch);
                merge(&mut def, &parent_def);
                def.prefabs.push(name.to_string());
            }
        }
    }

    // then the item's own fields
    apply_fields(&mut def, raw, attrs);
    def
}

fn merge(into: &mut ItemDef, from: &ItemDef) {
    macro_rules! take {
        ($field:ident) => {
            if into.$field.is_empty() && !from.$field.is_empty() {
                into.$field = from.$field.clone();
            }
        };
    }
    take!(item_name);
    take!(item_description);
    take!(item_class);
    take!(item_type_name);
    take!(item_slot);
    take!(item_quality);
    take!(craft_class);
    take!(craft_material_type);
    take!(base_item_name);
    take!(holiday_restriction);
    take!(image_inventory);
    if into.used_by_classes.is_empty() {
        into.used_by_classes = from.used_by_classes.clone();
    }
    if into.capabilities.is_empty() {
        into.capabilities = from.capabilities.clone();
    }
    // Static attributes are baked into every instance, including ones declared on a
    // prefab ("never craftable", "always tradable", marketability, ...). Losing them
    // here made the GUI report wrong tags for whole families of items.
    for (key, value) in &from.static_attrs {
        into.static_attrs.entry(*key).or_insert(*value);
    }
    if into.paintkit.is_none() {
        into.paintkit = from.paintkit;
    }
    for p in &from.prefabs {
        if !into.prefabs.contains(p) {
            into.prefabs.push(p.clone());
        }
    }
}

fn apply_fields(def: &mut ItemDef, raw: &Obj, attrs: &HashMap<String, u32>) {
    if let Some(v) = vdf::get_str(raw, "name") {
        def.name = v.to_string();
    }
    if let Some(v) = vdf::get_str(raw, "item_name") {
        def.item_name = v.to_string();
    }
    // Only override when the definition actually has the key; otherwise an inherited
    // value would be erased by `false`.
    if let Some(v) = vdf::get_str(raw, "propername") {
        def.propername = v == "1";
    }
    if let Some(v) = vdf::get_str(raw, "item_description") {
        def.item_description = v.to_string();
    }
    if let Some(v) = vdf::get_str(raw, "item_class") {
        def.item_class = v.to_string();
    }
    if let Some(v) = vdf::get_str(raw, "item_type_name") {
        def.item_type_name = v.to_string();
    }
    if let Some(v) = vdf::get_str(raw, "item_slot") {
        def.item_slot = v.to_string();
    }
    if let Some(v) = vdf::get_str(raw, "item_quality") {
        def.item_quality = v.to_string();
    }
    if let Some(v) = vdf::get_str(raw, "craft_class") {
        def.craft_class = v.to_string();
    }
    if let Some(v) = vdf::get_str(raw, "craft_material_type") {
        def.craft_material_type = v.to_string();
    }
    // static_attrs are attribute names, so they need the attribute table; wildcard handles
    // ""
    if let Some(static_attrs) = vdf::get_obj(raw, "static_attrs") {
        for (name, value) in static_attrs {
            let Some(text) = value.as_str() else { continue };
            let Some(id) = attrs.get(&name.to_ascii_lowercase()).copied() else {
                continue;
            };
            if let Ok(n) = text.trim().parse::<u32>() {
                def.static_attrs.insert(id, n);
            }
        }
    }
    if let Some(v) = vdf::get_str(raw, "base_item_name") {
        def.base_item_name = v.to_string();
    }
    if let Some(v) = vdf::get_str(raw, "holiday_restriction") {
        def.holiday_restriction = v.to_string();
    }
    if let Some(v) = vdf::get_str(raw, "image_inventory") {
        def.image_inventory = v.to_string();
    }
    if let Some(attrs) = vdf::get_obj(raw, "static_attrs") {
        if let Some(v) = vdf::get_str(attrs, "paintkit_proto_def_index") {
            def.paintkit = v.trim().parse::<u32>().ok();
        }
    }
    if let Some(classes) = vdf::get_obj(raw, "used_by_classes") {
        for (class, value) in classes {
            let enabled = value.as_str().map(|s| s != "0").unwrap_or(true);
            if enabled && !def.used_by_classes.contains(class) {
                def.used_by_classes.push(class.clone());
            }
        }
    }
    if let Some(caps) = vdf::get_obj(raw, "capabilities") {
        for (cap, value) in caps {
            let enabled = value.as_str().map(|s| s != "0").unwrap_or(true);
            if enabled && !def.capabilities.contains(cap) {
                def.capabilities.push(cap.clone());
            }
        }
    }
}

fn prettify_token(key: &str) -> String {
    let mut s = key.trim();
    if let Some(rest) = s.strip_prefix("Upgradeable ") {
        s = rest;
    }
    if let Some(rest) = s.strip_prefix("TF_") {
        s = rest;
    }
    s.replace('_', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r##"
    "items_game"
    {
        "items"
        {
            "13"
            {
                "name" "TF_WEAPON_SCATTERGUN"
                "prefab" "weapon_scattergun"
                "baseitem" "1"
            }
            "weapon_scattergun"
            {
                "item_class" "tf_weapon_scattergun"
                "craft_class" "weapon"
                "item_slot" "primary"
                "item_name" "#TF_Weapon_Scattergun"
                "used_by_classes" { "scout" "1" }
                "capabilities" { "nameable" "1" "can_craft_count" "1" }
            }
            "30019"
            {
                "name" "Haunted Hat"
                "item_class" "tf_wearable"
                "item_slot" "hat"
                "holiday_restriction" "halloween_or_fullmoon"
                "used_by_classes" { "scout" "1" "soldier" "1" }
            }
        }
        "attributes"
        {
            "198"
            {
                "name" "cannot craft"
                "attribute_class" "cannot_craft"
            }
        }
        "qualities" { "unique" "6" "strange" "11" }
    }
    "##;

    #[test]
    fn prefab_fields_are_inherited() {
        let schema = Schema::from_text(SAMPLE).unwrap();
        let scatter = schema.get(13).unwrap();
        assert_eq!(scatter.item_slot, "primary", "item_slot must come from the prefab");
        assert_eq!(scatter.item_class, "tf_weapon_scattergun");
        assert_eq!(scatter.classes(), &["scout".to_string()]);
        assert!(scatter.is_weapon());
        assert!(scatter.can_craft_count());
    }

    #[test]
    fn halloween_restriction_comes_from_schema_not_name() {
        let schema = Schema::from_text(SAMPLE).unwrap();
        let hat = schema.get(30019).unwrap();
        assert!(hat.is_halloween_only());
        assert!(hat.is_cosmetic());
        assert!(!hat.is_weapon());
        assert_eq!(hat.classes().len(), 2);
    }

    #[test]
    fn attributes_resolve_by_name() {
        let schema = Schema::from_text(SAMPLE).unwrap();
        assert_eq!(schema.attr("cannot craft"), Some(198));
        assert_eq!(schema.attr("CANNOT CRAFT"), Some(198));
        assert_eq!(schema.quality_name(11), "strange");
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    fn synthetic_schema(defs: usize) -> String {
        let mut out = String::from("\"items_game\"
{
	\"items\"
	{
");
        for i in 1..=defs {
            out.push_str(&format!(
                "		\"{i}\"
		{{
			\"name\"	\"Item {i}\"
		}}
"
            ));
        }
        out.push_str("	}
}
");
        out
    }

    /// A kill during the download used to leave a truncated items_game.txt behind. The
    /// lenient parser accepted it, so the app ran with a schema missing almost every
    /// definition until the cache folder was deleted by hand.
    #[test]
    fn truncated_cache_is_discarded_and_replaced() {
        let dir = std::env::temp_dir().join("tf2sorter-cache-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("items_game.txt");

        // cut off after three defs
        let full = synthetic_schema(1001);
        let cut = &full[..full.len() / 400];
        std::fs::write(&path, cut).unwrap();
        assert!(Schema::read_cache(&path).is_none(), "a truncated cache must be rejected");
        assert!(!path.exists(), "and removed so the next run refetches");

        // a complete schema still loads
        std::fs::write(&path, synthetic_schema(1001)).unwrap();
        let schema = Schema::read_cache(&path).expect("complete cache must parse");
        assert_eq!(schema.items.len(), 1001);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
#[cfg(test)]
mod grade_tests {
    use super::*;

    /// Grade names and colours are the game's own: the four war paint grades plus the two
    /// upper tiers, straight from clientscheme.res / the TF2 wiki.
    #[test]
    fn grades_match_the_game() {
        for (rarity, name, rgb) in [
            ("common", "CIVILIAN", (176, 195, 217)),
            ("uncommon", "FREELANCE", (94, 152, 217)),
            ("rare", "MERCENARY", (75, 105, 255)),
            ("mythical", "COMMANDO", (136, 71, 255)),
            ("legendary", "ASSASSIN", (211, 44, 230)),
            ("ancient", "ELITE", (235, 75, 75)),
        ] {
            assert_eq!(grade_name(rarity), Some(name));
            assert_eq!(grade_colour(rarity), Some(rgb));
        }
        assert_eq!(grade_name("nonsense"), None);
    }
}
