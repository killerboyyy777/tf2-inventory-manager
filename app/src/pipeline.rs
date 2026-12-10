//! Shared pipeline: load → classify → layout → plan.
//!
//! Both the CLI and the GUI go through here so they can never disagree about what
//! the sort will do.

use crate::layout;
use crate::planner::{self, Move};
use crate::rules::{self, Kind};
use crate::schema::Schema;
use crate::session::Session;
use std::collections::HashMap;
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};

pub const SLOTS_PER_PAGE: u32 = 50;

#[derive(Debug, Clone)]
pub struct ItemView {
    pub pos: u32,
    pub id: u64,
    pub defindex: u32,
    pub name: String,
    /// the base item name ("The Iron Bomber"), kept when a skin replaces `name`
    pub weapon: String,
    pub quality: u32,
    /// item level as reported by the GC; used by the Level sort key.
    pub level: u32,
    pub slot: String,
    pub class: String,
    pub kind: Kind,
    pub halloween: bool,
    pub craftable: Option<bool>,
    /// `capabilities.paintable` from the schema; paint cans can only target these.
    pub paintable: bool,
    pub tradable: Option<bool>,
    /// tradable *and* not flagged unmarketable
    pub marketable: Option<bool>,
    /// in-game style detail lines: level, custom name, spells, killstreak, strange counters
    pub info: Vec<String>,
    /// remaining uses for usable items (dueling mini-game 5, noise maker 25); 0 for the rest
    pub uses: u32,
    /// `image_inventory` path, e.g. "backpack/weapons/c_models/c_scattergun"
    pub icon: String,
    /// Steam economy `icon_url`, used when the VPK has no texture for this def. For a
    /// decorated weapon this is the painted render.
    pub icon_url: String,
    /// second URL to try when the first one 404s
    pub icon_url_alt: String,
    /// in-game description text (`item_description` localisation token)
    pub desc: String,
    /// war paint grade as a rarity key ("mythical"); None for everything else. War paints
    /// are Unique but their border follows the grade, not the quality. Decorated weapons
    /// take their grade the same way, from the paintkit they carry.
    pub grade: Option<String>,
    /// the strange rank name at this kill count ("Hale's Own"), when it is a strange weapon
    pub strange_rank: Option<String>,
    /// paintkit id from attribute 834, for decorated weapons
    pub paintkit: Option<u32>,
    /// wear bucket of a war paint ("Factory New" ... "Battle Scarred")
    pub wear: String,
    /// custom decal id (Conscientious Objector, Flair): attributes 152 + 227 hold the two
    /// halves of the UGC file id
    pub decal: Option<u64>,
    /// (class, slot) pairs the item is equipped on, straight from the GC
    pub equipped: Vec<(u32, u32)>,
    /// the GC's "new item" bit (inventory token bit 30)
    pub is_new: bool,
}

/// The wear bucket (1..5, Factory New .. Battle Scarred) of a decorated item, if it
/// carries wear at all. This is the single source for the wear name, the tooltip and
/// the icon URL.
pub fn wear_name(item: &crate::inventory::Item, schema: &Schema) -> Option<u32> {
    // 835 is a taunt invisibility attribute in items_game.txt, not wear. Valve's
    // names are in the schema, with the numeric defaults kept as a fallback.
    let wear_id = schema
        .attributes
        .get("texture_wear_default")
        .copied()
        .unwrap_or(749);
    let applied_id = schema
        .attributes
        .get("set_item_texture_wear")
        .copied()
        .unwrap_or(725);
    let bits = item
        .attributes
        .iter()
        .find(|(a, _)| *a == wear_id)
        .or_else(|| item.attributes.iter().find(|(a, _)| *a == applied_id))
        .map(|(_, v)| *v)?;
    Some(wear_bucket(bits))
}

/// The game's name for a wear bucket.
pub fn wear_label(bucket: Option<u32>) -> &'static str {
    match bucket {
        Some(1) => "Factory New",
        Some(2) => "Minimal Wear",
        Some(3) => "Field-Tested",
        Some(4) => "Well-Worn",
        Some(_) => "Battle Scarred",
        None => "",
    }
}

/// TF2 wear goes Factory New .. Battle Scarred; scrap.tf numbers them 1..5.
fn wear_bucket(bits: u32) -> u32 {
    let f = f32::from_bits(bits);
    if !f.is_finite() {
        return 1;
    }
    if f < 0.07 {
        1
    } else if f < 0.15 {
        2
    } else if f < 0.38 {
        3
    } else if f < 0.45 {
        4
    } else {
        5
    }
}

#[derive(Debug, Clone)]
pub struct CategoryView {
    pub name: String,
    pub count: usize,
    pub start_page: u32,
    pub end_page: u32,
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub steam_id: u64,
    pub slots: u32,
    pub pages: u32,
    pub items: Vec<ItemView>,
    pub categories: Vec<CategoryView>,
    pub desired: BTreeMap<u32, u64>,
    pub moves: Vec<Move>,
    pub notes: Vec<String>,
    /// Every definition a paint kit can be applied to, as (defindex, display name),
    /// sorted by name. Schema-driven, so definitions the player does not own are included.
    pub paint_targets: Vec<(u32, String)>,
}

/// Steam ships the localization as UTF-16LE. English is always installed, and it is what we
/// read by default so item names match the schema and stay inside TF2 Build's Latin glyph set.
///
/// If English is somehow absent, whatever `tf_*.txt` the install does have is used instead of
/// falling back to raw `#TF_...` tokens. `TF_LOCALE_TXT` (or the older `TF_ENGLISH_TXT`) picks
/// an explicit file.
pub fn token_paths() -> Vec<std::path::PathBuf> {
    let mut out: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(explicit) = std::env::var("TF_LOCALE_TXT").or_else(|_| std::env::var("TF_ENGLISH_TXT")) {
        out.push(explicit.into());
    }

    let mut dirs: Vec<std::path::PathBuf> = Vec::new();
    for drive in 'C'..='Z' {
        for prefix in ["Steam", "Program Files (x86)/Steam", "Program Files/Steam"] {
            dirs.push(
                format!("{drive}:/{prefix}/steamapps/common/Team Fortress 2/tf/resource").into(),
            );
        }
    }

    if let Some(dir) = dirs.iter().find(|d| d.exists()) {
        out.push(dir.join("tf_english.txt"));
        // any other language, alphabetically, so a non-English install still gets names
        let mut others: Vec<std::path::PathBuf> = std::fs::read_dir(dir)
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.starts_with("tf_") && n.ends_with(".txt"))
                    })
                    .collect()
            })
            .unwrap_or_default();
        others.sort();
        out.extend(others);
    }
    out
}

fn apply_localization(schema: &mut Schema) {
    // The game directory we are actually running next to is the one that matters: the
    // steam_api64.dll we loaded points straight at it. Guessing drives missed libraries
    // like "E:/SteamLibrary/steamapps/common/Team Fortress 2", and without these tokens
    // every name falls back to the schema's internal label ("CI Bar C").
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    // An explicit override always wins.
    if let Ok(explicit) = std::env::var("TF_LOCALE_TXT").or_else(|_| std::env::var("TF_ENGLISH_TXT")) {
        candidates.push(std::path::PathBuf::from(explicit));
    }
    let mut others = Vec::new();
    if let Some(tf) = crate::icons::tf_dir() {
        let resource = tf.join("resource");
        candidates.push(resource.join("tf_english.txt"));
        if let Ok(rd) = std::fs::read_dir(&resource) {
            others = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("tf_") && n.ends_with(".txt"))
                })
                .collect();
            others.sort();
        }
    }
    // Cached English goes before other languages: a sorted tf_chinese.txt must not
    // win just because no local tf_english.txt exists.
    if let Some(p) = cached_localization() {
        candidates.push(p);
    }
    candidates.extend(others);
    if std::env::var_os("TF_NAMES_FROM_VPK").is_none() {
        candidates.extend(token_paths());
    }

    for p in candidates {
        if !p.exists() {
            continue;
        }
        match schema.load_tokens(&p) {
            Ok(n) if n > 0 => {
                eprintln!("[names] {n} tokens from {}", p.display());
                return;
            }
            Ok(_) => {}
            Err(e) => eprintln!("[names] {} failed: {e:#}", p.display()),
        }
    }
    eprintln!("[names] no localisation found, item names will be raw");
}

/// Schema straight from the on-disk cache — no Steam session needed, so `def`,
/// icon and name checks still work while the GC is unreachable.
pub fn load_cached_schema() -> Result<Schema> {
    // `load_or_download` owns the cache lock, validates the cached file (a truncated
    // one is discarded) and downloads once from Valve's mirror via SteamDatabase when
    // needed. Keeping that logic in one place also removes the parallel-test race that
    // used to let one thread delete a cache another thread had just written.
    let cache = std::path::Path::new("cache/items_game.txt");
    let mut schema = Schema::load_or_download(cache, SCHEMA_MIRROR)
        .context("loading items_game.txt")?;
    apply_localization(&mut schema);
    Ok(schema)
}

/// Only used when there is no local cache. SteamDatabase mirrors the file Valve ships.
const SCHEMA_MIRROR: &str =
    "https://raw.githubusercontent.com/SteamDatabase/GameTracking-TF2/master/tf/scripts/items/items_game.txt";

/// Valve ships tf_english.txt as a plain file, so a game install is not actually
/// needed for readable names. Same tracker as the schema mirror, different path.
const LOCALIZATION_MIRROR: &str =
    "https://raw.githubusercontent.com/SteamTracking/GameTracking-TF2/master/tf/resource/tf_english.txt";
static LOCALIZATION_LOCK: Mutex<()> = Mutex::new(());

/// Public, automatically refreshed copy of Valve's economy schema. It carries the
/// `image_url` field that items_game.txt lacks, so a machine with no game VPK can
/// still draw icon tiles. Parsed once per process, cached on disk between runs.
const ICON_SCHEMA_MIRROR: &str =
    "https://raw.githubusercontent.com/tsuza/tf2-item-schema/master/files/item_schema_json.txt";
static ICON_SCHEMA_LOCK: Mutex<()> = Mutex::new(());
static ICON_URLS: OnceLock<HashMap<u32, String>> = OnceLock::new();

fn parse_icon_urls(body: &str) -> HashMap<u32, String> {
    let mut out = HashMap::new();
    let Ok(root) = serde_json::from_str::<serde_json::Value>(body) else {
        return out;
    };
    let Some(items) = root
        .get("result")
        .and_then(|r| r.get("items"))
        .and_then(|v| v.as_array())
    else {
        return out;
    };
    for item in items {
        let (Some(defindex), Some(url)) = (
            item.get("defindex").and_then(|v| v.as_u64()),
            item.get("image_url").and_then(|v| v.as_str()),
        ) else {
            continue;
        };
        if url.is_empty() {
            continue;
        }
        // Valve's old schema uses http:// links; the CDN serves them over https too.
        out.insert(defindex as u32, url.replacen("http://", "https://", 1));
    }
    out
}

/// defindex -> backpack icon URL, from a cached public schema. Empty if unavailable;
/// the game VPK and per-item Steam CDN icons both take precedence over this.
pub fn icon_urls() -> &'static HashMap<u32, String> {
    ICON_URLS.get_or_init(|| {
        let cache = std::path::Path::new("cache/schema_items.json");
        let body = match std::fs::read_to_string(cache) {
            Ok(body) if body.len() > 100_000 => body,
            _ => match fetch_icon_schema(cache) {
                Ok(body) => body,
                Err(e) => {
                    eprintln!("[icons] no CDN icon fallback: {e:#}");
                    return HashMap::new();
                }
            },
        };
        let urls = parse_icon_urls(&body);
        eprintln!("[icons] {} CDN icon URLs cached", urls.len());
        urls
    })
}

fn fetch_icon_schema(cache: &std::path::Path) -> Result<String> {
    let _guard = ICON_SCHEMA_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Ok(body) = std::fs::read_to_string(cache) {
        if body.len() > 100_000 {
            return Ok(body);
        }
    }
    eprintln!("[icons] caching CDN icon URLs (no game install needed)");
    let fetched = (|| -> Result<String> {
        let mut response = ureq::get(ICON_SCHEMA_MIRROR).call()?;
        Ok(response.body_mut().read_to_string()?)
    })()?;
    if fetched.len() < 100_000 {
        anyhow::bail!("icon schema mirror returned an unexpectedly small file");
    }
    if let Some(dir) = cache.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = cache.with_extension(format!("json.tmp.{}", std::process::id()));
    std::fs::write(&tmp, &fetched)?;
    std::fs::rename(&tmp, cache)?;
    Ok(fetched)
}

/// Return a cached copy of tf_english.txt, fetching it once if the game did not
/// provide one. Failures are soft: raw schema names are still usable.
fn cached_localization() -> Option<std::path::PathBuf> {
    let _guard = LOCALIZATION_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let cache = std::path::Path::new("cache/tf_english.txt");
    if std::fs::metadata(cache).map(|m| m.len() > 100_000).unwrap_or(false) {
        return Some(cache.to_path_buf());
    }
    eprintln!("[names] caching Valve's tf_english.txt (no game install needed)");
    let fetched = (|| -> Result<String> {
        let mut response = ureq::get(LOCALIZATION_MIRROR).call()?;
        Ok(response.body_mut().read_to_string()?)
    })();
    let body = match fetched {
        Ok(body) => body,
        Err(e) => {
            eprintln!("[names] could not fetch localisation: {e:#}");
            return None;
        }
    };
    if body.len() < 100_000 {
        eprintln!("[names] mirror returned an unexpectedly small file");
        return None;
    }
    if let Some(dir) = cache.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = cache.with_extension(format!("txt.tmp.{}", std::process::id()));
    if std::fs::write(&tmp, &body).is_err() || std::fs::rename(&tmp, cache).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return None;
    }
    Some(cache.to_path_buf())
}

pub fn load_schema(session: &Session) -> Result<Schema> {
    let url = session
        .schema_url
        .clone()
        .ok_or_else(|| anyhow::anyhow!("the GC has not sent the item schema URL yet"))?;
    let cache = std::path::Path::new("cache/items_game.txt");
    let mut schema = Schema::load_or_download(cache, &url)?;
    apply_localization(&mut schema);
    Ok(schema)
}

/// Build the full sort plan from whatever is currently in the session.
pub fn build(session: &mut Session) -> Result<Plan> {
    session.load_backpack(std::time::Duration::from_secs(40))?;
    let schema = load_schema(session)?;
    let attrs = rules::AttrIds::from_schema(&schema);
    let ruleset = rules::default_ruleset();
    let mut notes = Vec::new();

    // TF2SORTER_DUMP=<path> writes the raw items and their attributes, so the flags the
    // tooltip shows can be checked against what the GC actually sends.
    if let Ok(path) = std::env::var("TF2SORTER_DUMP") {
        let mut out = String::from("{\"items\":[
");
        for i in &session.inv.items {
            let attrs: Vec<String> = i
                .attributes
                .iter()
                .map(|(d, v)| format!("[{d},{v}]"))
                .collect();
            out.push_str(&format!(
                "{{\"id\":{},\"pos\":{},\"def\":{},\"quality\":{},\"origin\":{},\"flags\":{},\"qty\":{},\"attrs\":[{}]}},
",
                i.id, i.position, i.def_index, i.quality, i.origin, i.flags, i.quantity,
                attrs.join(",")
            ));
        }
        out.push_str("]}
");
        let _ = std::fs::write(&path, out);
    }

    // Keep unplaced items (position 0) in the plan. The GC reports newly granted items
    // that way until TF2 assigns them a slot, and dropping them here made fresh items
    // such as Gift-Stuffed Stockings invisible in the GUI and in ACTIONS.
    let mut classified: Vec<rules::Classified> = session
        .inv
        .items
        .iter()
        .map(|i| rules::classify(i, &schema, &attrs))
        .collect();
    let unplaced_count = session.inv.items.iter().filter(|i| i.position == 0).count();
    if unplaced_count > 0 {
        notes.push(format!(
            "{unplaced_count} unplaced item(s) shown below the backpack"
        ));
    }

    // Items with no schema name, and defs whose backpack texture Valve never
    // shipped: the community inventory fills in both name and icon_url.
    // Cached to disk for 6h, so after the first run this is free.
    let mut community_icons: HashMap<u64, String> = HashMap::new();
    if std::env::var_os("TF2SORTER_NO_COMMUNITY").is_none() {
        match crate::community::Names::fetch(session.inv.steam_id) {
            Ok(names) => {
                let mut patched = 0;
                let mut icon_count = 0;
                for c in classified.iter_mut() {
                    let Some(e) = names.get(c.item.id) else { continue };
                    let unknown = c
                        .def
                        .map(|d| d.item_class.is_empty() && d.item_name.is_empty())
                        .unwrap_or(true);
                    if unknown && !e.name.is_empty() {
                        c.name = e.name.clone();
                        if c.kind == Kind::Other {
                            c.kind = match crate::community::kind_from_type(&e.kind) {
                                Some("crate") => Kind::Crate,
                                Some("tool") => Kind::Tool,
                                Some("cosmetic") => Kind::Cosmetic,
                                Some("weapon") => Kind::Weapon,
                                _ => c.kind,
                            };
                        }
                        patched += 1;
                    }
                    // The GC's own flags win; Steam's community tags only fill in what
                    // the GC did not say ("Tradable, Not Marketable" on a plain weapon)
                    if let Some(v) = e.tradable {
                        if c.tradable.is_none() {
                            c.tradable = Some(v);
                        }
                    }
                    if let Some(v) = e.marketable {
                        if c.marketable.is_none() {
                            c.marketable = Some(v);
                        }
                    }
                    if !e.icon_url.is_empty() {
                        // kept for every item: the UI falls back to it when the
                        // VPK has no texture for this def (e.g. Mad Milk)
                        community_icons.insert(c.item.id, e.icon_url.clone());
                        icon_count += 1;
                    }
                }
                if patched > 0 {
                    notes.push(format!("named {patched} item(s) from the community inventory"));
                }
                if icon_count > 0 {
                    notes.push(format!("{icon_count} item(s) using CDN icons"));
                }
            }
            Err(e) => notes.push(format!("community inventory unavailable: {e}")),
        }
    }
    let _ = &community_icons;

    // Only placed items participate in the rearrangement. Unplaced ones are shown and
    // can be used via ACTIONS, but must not be given a plan slot by the sorter.
    let mut order: Vec<usize> = classified
        .iter()
        .enumerate()
        .filter(|(_, c)| c.item.position > 0)
        .map(|(i, _)| i)
        .collect();
    order.sort_by(|a, b| {
        let ca = &classified[*a];
        let cb = &classified[*b];
        rules::class_rank(&ca.classes)
            .cmp(&rules::class_rank(&cb.classes))
            .then(rules::slot_rank(&ca.slot).cmp(&rules::slot_rank(&cb.slot)))
            .then(ca.name.cmp(&cb.name))
    });

    let ordered_refs: Vec<&rules::Classified> = order.iter().map(|i| &classified[*i]).collect();
    let assignment = ruleset.assign(&ordered_refs);

    let names = ruleset.all_names();
    let mut buckets: Vec<Vec<usize>> = vec![Vec::new(); ruleset.categories.len() + 1];
    for (pos, item_idx) in order.iter().enumerate() {
        buckets[assignment[pos]].push(*item_idx);
    }

    let layout_order = [
        "Crafting Weapons",
        "Halloween",
        "Strange & Killstreak",
        "Warpaints",
        "Cosmetics",
        "Achievement",
        "Tokens",
        "Currency",
        "Crates & Tools",
        "Unsorted",
        "Weapon Collection",
    ];

    let mut inputs: Vec<layout::CategoryInput> = Vec::new();
    for name in layout_order {
        let Some(idx) = names.iter().position(|n| n == name) else { continue };
        let items: Vec<u64> = buckets[idx].iter().map(|i| classified[*i].item.id).collect();
        inputs.push(layout::CategoryInput {
            name: name.to_string(),
            items,
            start_page: if name == "Crafting Weapons" { Some(1) } else { None },
            keep_together: name != "Crates & Tools",
            trailing_gap: 0,
            separator: None,
        });
    }

    let layout_plan = layout::build(&inputs, session.inv.slots)?;
    let desired: BTreeMap<u32, u64> =
        layout_plan.placements.iter().map(|p| (p.slot, p.item)).collect();

    let current: BTreeMap<u32, u64> = session
        .inv
        .items
        .iter()
        .filter(|i| i.position > 0)
        .map(|i| (i.position, i.id))
        .collect();

    let moves = planner::plan(&current, &desired, session.inv.slots)?;
    planner::simulate(&current, &moves, session.inv.slots)?;

    let items = classified
        .iter()
        .map(|c| {
            // A decorated weapon carries its paint as attribute 834. That id resolves to a
            // war paint item, which is where the skin's name, grade and artwork live.
            let paintkit = c
                .item
                .attributes
                .iter()
                .find(|(def, _)| *def == 834)
                .map(|(_, v)| *v)
                // war paint items carry it on the definition instead
                .or_else(|| c.def.and_then(|d| d.paintkit));
            let warpaint_def = paintkit.and_then(|pk| schema.warpaint_defindex(pk));
            let grade = schema
                .paint_grade(c.item.def_index)
                .or_else(|| paintkit.and_then(|pk| schema.paint_grade_for_paintkit(pk)))
                .map(|g| g.to_string());
            let skin = paintkit.and_then(crate::schema::paintkit_name);
            // One wear bucket drives the name, the tooltip and both icon URLs.
            let wear = wear_name(c.item, &schema);
            let base_name = c
                .def
                .map(|d| schema.base_name(d))
                .unwrap_or_else(|| c.name.clone());
            // The game composes "<Paintkit> <BaseItemName> (<Wear>)" for decorated items.
            let name = match skin {
                Some(kit) => {
                    let mut name = format!("{kit} {base_name}");
                    if wear.is_some() {
                        name.push_str(&format!(" ({})", wear_label(wear)));
                    }
                    name
                }
                None => c.name.clone(),
            };
            let strange_rank = crate::rules::attr_value(c.item, attrs.kill_eater)
                .and_then(|kills| schema.strange_rank(kills));
            // Decorated weapons: scrap.tf publishes a render of the actual painted weapon,
            // keyed by weapon, paintkit, wear and style. Valve ships no such image - the
            // game renders the model live - so this is the closest thing to the backpack.
            let icon_url = match (paintkit, warpaint_def) {
                (Some(kit), Some(_)) => format!(
                    "https://scrap.tf/img/items/warpaint/{}_{}_{}_0.png",
                    c.item.def_index,
                    kit,
                    wear.unwrap_or(1)
                ),
                _ => community_icons
                    .get(&c.item.id)
                    .cloned()
                    .or_else(|| icon_urls().get(&c.item.def_index).cloned())
                    .unwrap_or_default(),
            };
            let icon_url_alt = if warpaint_def.is_some() {
                format!(
                    "https://scrap.tf/img/items/warpaint/{}_{}_{}_0.png",
                    c.item.def_index,
                    paintkit.unwrap_or(0),
                    wear.unwrap_or(1)
                )
            } else {
                String::new()
            };
            let style_icon = c
                .def
                .and_then(|d| schema.style_image(d, c.item.style))
                .map(str::to_string);
            ItemView {
            pos: c.item.position,
            id: c.item.id,
            defindex: c.item.def_index,
            // a name tag replaces the title outright, quoted the way the game prints it
            name: if c.item.custom_name.trim().is_empty() {
                qualified_name(
                    &name_with_series(&name, c.kind, c.item),
                    c.quality,
                    c.item,
                    strange_rank.as_deref(),
                )
            } else {
                format!("\"{}\"", c.item.custom_name.trim())
            },
            weapon: if skin.is_some() { base_name.clone() } else { c.name.clone() },
            quality: c.quality,
            level: c.item.level,
            slot: c.slot.clone(),
            class: if c.classes.is_empty() {
                "all-class".to_string()
            } else {
                c.classes.join("+")
            },
            kind: c.kind,
            halloween: c.halloween,
            craftable: c.craftable,
            paintable: c
                .def
                .map(|d| d.capabilities.iter().any(|cap| cap == "paintable"))
                .unwrap_or(false),
            tradable: c.tradable,
            marketable: c.marketable,
            info: info_lines(&schema, c.item, &attrs, c.def),
            wear: wear_label(wear).to_string(),
            strange_rank,
            uses: c.item.quantity,
            icon: if warpaint_def.is_some() {
                String::new() // no VPK texture for a painted weapon
            } else {
                style_icon
                    .or_else(|| c.def.map(|d| d.image_inventory.clone()))
                    .unwrap_or_default()
            },
            icon_url,
            icon_url_alt,
            // a custom description replaces the schema's, quoted like the game
            desc: item_description(&schema, c.def, c.item),
            grade,
            paintkit,
            decal: {
                let lo = c.item.attributes.iter().find(|(d, _)| *d == 152).map(|(_, v)| *v);
                let hi = c.item.attributes.iter().find(|(d, _)| *d == 227).map(|(_, v)| *v);
                match (lo, hi) {
                    (Some(lo), Some(hi)) if lo != 0 || hi != 0 => {
                        Some(((hi as u64) << 32) | lo as u64)
                    }
                    _ => None,
                }
            },
            equipped: c.item.equipped.clone(),
            is_new: c.item.is_new,
            }
        })
        .collect();

    let categories = layout_plan
        .spans
        .iter()
        .map(|s| CategoryView {
            name: s.name.clone(),
            count: s.count,
            start_page: s.start_page,
            end_page: s.end_page,
        })
        .collect();

    Ok(Plan {
        steam_id: session.inv.steam_id,
        slots: session.inv.slots,
        pages: layout_plan.pages_used,
        items,
        categories,
        desired,
        moves,
        notes,
        paint_targets: schema.paint_targets(),
    })
}

/// Apply the plan: backup, batch, refresh, verify. Returns a human summary.



/// The single description the tooltip shows. A custom description replaces the schema's,
/// quoted the way the game prints it; it is never appended to it.
fn item_description(
    schema: &Schema,
    def: Option<&crate::schema::ItemDef>,
    item: &crate::inventory::Item,
) -> String {
    let custom = item.custom_desc.trim();
    if !custom.is_empty() {
        return format!("\"{custom}\"");
    }
    def.map(|d| schema.description(d)).unwrap_or_default()
}

/// The quality word the game puts in front of an item name. A paintkit item never says
/// "Decorated": its rarity line carries the grade instead.
fn quality_prefix(quality: u32, item: &crate::inventory::Item) -> &'static str {
    let has_paintkit = item.attributes.iter().any(|(d, _)| *d == 834);
    match quality {
        1 => "Genuine",
        3 => "Vintage",
        5 => "Unusual",
        7 => "Community",
        8 => "Valve",
        9 => "Self-Made",
        11 => "Strange",
        13 => "Haunted",
        14 => "Collector's",
        15 if !has_paintkit => "Decorated",
        _ => "",
    }
}

/// Killstreak prefix for a tier (1 killstreak, 2 specialized, 3 professional).
fn killstreak_prefix(tier: u32) -> Option<&'static str> {
    match tier {
        1 => Some("Killstreak"),
        2 => Some("Specialized Killstreak"),
        3 => Some("Professional Killstreak"),
        _ => None,
    }
}

/// The name the game prints, in the game's own order:
/// `[Quality][Festivized][Killstreak][Australium][Duck] Base[ Series #N][ #craft]`.
///
/// A strange rank replaces the "Strange" quality word ("Hale's Own Rocket Launcher");
/// for Strange Unusual and friends the rank goes *before* the quality.
fn qualified_name(
    name: &str,
    quality: u32,
    item: &crate::inventory::Item,
    strange_rank: Option<&str>,
) -> String {
    let has = |idx: u32| item.attributes.iter().any(|(d, v)| *d == idx && *v != 0);
    let value = |idx: u32| {
        item.attributes
            .iter()
            .find(|(d, _)| *d == idx)
            .map(|(_, v)| attr_number(*v))
    };
    let mut parts: Vec<String> = Vec::new();

    let prefix = quality_prefix(quality, item);
    match strange_rank {
        // the rank IS the quality word for plain strange items
        Some(rank) if quality == crate::rules::QUALITY_STRANGE => parts.push(rank.to_string()),
        Some(rank) => {
            parts.push(rank.to_string());
            if !prefix.is_empty() {
                parts.push(prefix.to_string());
            }
        }
        None if !prefix.is_empty() => parts.push(prefix.to_string()),
        None => {}
    }

    if has(2053) {
        parts.push("Festivized".to_string());
    }
    // The game promotes a killstreak to professional/specialized when the eye or
    // sheen attribute is present, even if the tier attribute lags behind.
    let mut tier = value(2025).unwrap_or(0);
    if has(2013) {
        tier = 3;
    } else if has(2014) {
        tier = 2;
    }
    if let Some(killstreak) = killstreak_prefix(tier) {
        parts.push(killstreak.to_string());
    }
    if has(2027) {
        parts.push("Australium".to_string());
    }
    // Duck Journal rank prefix
    if value(701).unwrap_or(0) > 0 {
        parts.push("Duck".to_string());
    }

    parts.push(name.to_string());
    let mut out = parts.join(" ");

    // craft numbers are only shown for the first 100 of a def, like the game
    if let Some(n) = value(229) {
        if n > 0 && n <= 100 {
            out.push_str(&format!(" #{n}"));
        }
    }
    out
}

/// Crates all share one schema name ("Mann Co. Supply Crate"); the game shows the series
/// too, as " Series #N" (attribute 187, or "series number" 2031).
fn name_with_series(name: &str, kind: Kind, item: &crate::inventory::Item) -> String {
    if kind != Kind::Crate || name.contains('#') {
        return name.to_string();
    }
    let value = |idx: u32| {
        item.attributes
            .iter()
            .find(|(d, _)| *d == idx)
            .map(|(_, v)| attr_number(*v))
    };
    // some crates are self-describing and carry a hidden series
    if value(744).unwrap_or(0) != 0 {
        return name.to_string();
    }
    match value(187).or_else(|| value(2031)) {
        Some(n) if n > 0 => format!("{name} Series #{n}"),
        _ => name.to_string(),
    }
}

/// 1234 -> "1,234", the way the game groups counters.
fn thousands(n: u32) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}


/// Valve stores most numeric attributes as floats, but the GC packet carries their raw bits:
/// 1157300224 is 1984.0f. Small values are plain integers (a kill count of 13,656 stays as
/// it is).
fn attr_number(raw: u32) -> u32 {
    let looks_float = raw > 0x00FF_FFFF;
    if looks_float {
        let f = f32::from_bits(raw);
        if f.is_finite() && f >= 0.0 && f < 1.0e7 {
            return f as u32;
        }
    }
    raw
}

/// Killstreaker names: the attribute holds an effect index, and the game's strings are
/// "Attrib_KillStreakEffect<id>". Live items store a lower index than the string table
/// (a Hypno-Beam rifle reports 1984 for 2008), so try the raw id first and then the table
/// offset the game itself uses.
fn killstreaker_name(schema: &Schema, value: u32) -> Option<String> {
    if let Some(name) = schema.token(&format!("Attrib_KillStreakEffect{value}")) {
        return Some(name.clone());
    }
    for offset in [24u32, 23, 25, 0] {
        let id = value.wrapping_add(offset);
        if let Some(name) = schema.token(&format!("Attrib_KillStreakEffect{id}")) {
            return Some(name.clone());
        }
    }
    None
}

/// TF2 class id -> name, as `equipped_state` numbers them.
pub fn class_name(id: u32) -> &'static str {
    match id {
        1 => "Scout",
        2 => "Soldier",
        3 => "Pyro",
        4 => "Demoman",
        5 => "Heavy",
        6 => "Engineer",
        7 => "Medic",
        8 => "Sniper",
        9 => "Spy",
        _ => "",
    }
}

/// Loadout slot id -> name, as `equipped_state` numbers them.
pub fn equip_slot_name(id: u32) -> &'static str {
    match id {
        0 => "Primary",
        1 => "Secondary",
        2 => "Melee",
        _ => "",
    }
}

/// The lines TF2 prints under an item's name in the backpack tooltip, in the game's order:
/// level + type (or the rarity line), style / paint / holiday, spells, killstreak, strange
/// counters, the generic attribute list, collection / set / loot list, then the flags.
pub fn info_lines(
    schema: &Schema,
    item: &crate::inventory::Item,
    attrs: &rules::AttrIds,
    def: Option<&crate::schema::ItemDef>,
) -> Vec<String> {
    use std::collections::HashSet;

    let mut out: Vec<String> = Vec::new();
    let attr = |idx: Option<u32>| -> Option<u32> {
        let idx = idx?;
        item.attributes.iter().find(|(d, _)| *d == idx).map(|(_, v)| *v)
    };
    // The GC only sends per-item attributes; "cannot trade" and friends are often baked
    // into the definition's static_attrs instead.
    let def_attr = |idx: u32| -> Option<u32> {
        attr(Some(idx)).or_else(|| def.and_then(|d| d.static_attrs.get(&idx).copied()))
    };
    let has = |idx: u32| def_attr(idx).is_some_and(|v| v != 0);

    let paintkit = def_attr(834);
    // Rarity is a paintkit property in the game (ordinary cosmetics have no rarity on
    // their definition), so only paint items get the grade line.
    let grade = if paintkit.is_some() {
        paintkit
            .and_then(|pk| schema.paint_grade_for_paintkit(pk))
            .or_else(|| def.and_then(|d| schema.paint_grade(d.defindex)))
            .map(str::to_string)
    } else {
        None
    };
    let strange_rank = attrs
        .kill_eater
        .and_then(|id| attr(Some(id)))
        .and_then(|kills| schema.strange_rank(kills));
    let wear = wear_name(item, schema);

    // "Level 1 Sniper Rifle" - the game drops it for paintkit items, items with a
    // rarity line, and strange items (whose rank line replaces it).
    if paintkit.is_none() && grade.is_none() && strange_rank.is_none() {
        let type_name = def
            .map(|d| schema.display_type(d))
            .unwrap_or_default();
        if type_name.is_empty() {
            out.push(format!("LEVEL {}", item.level));
        } else {
            out.push(format!("LEVEL {} {}", item.level, type_name.to_uppercase()));
        }
    }

    // rarity line for war paints / decorated weapons: "Commando Grade Scattergun (Factory New)"
    if let Some(grade) = &grade {
        let type_name = def
            .map(|d| schema.display_type(d))
            .unwrap_or_default();
        let rarity = schema.rarity_name(grade);
        let line = match wear {
            Some(_) => format!("{rarity} Grade {type_name} ({})", wear_label(wear)),
            None => format!("{rarity} Grade {type_name}"),
        };
        out.push(line.trim().replace("  ", " "));
    }

    // style: "Style: Gem Only"
    if let Some(d) = def {
        if let Some(style) = schema.style_name(d, item.style) {
            let line = schema
                .token("Econ_Style_Desc")
                .map(|t| t.replace("%s1", &style))
                .unwrap_or_else(|| format!("Style: {style}"));
            out.push(line);
        }
    }

    // paint colour (attributes 142 / 261), resolved through the paint can definitions
    for id in [142u32, 261] {
        if let Some(raw) = def_attr(id) {
            if let Some(name) = schema.paint_color_name(raw) {
                let line = schema
                    .token("Econ_Paint_Name")
                    .map(|t| t.replace("%s1", &name))
                    .unwrap_or_else(|| format!("Paint Color: {name}"));
                out.push(line);
            }
        }
    }

    // holiday restriction, from the definition: "Holiday Restriction: Halloween / Full Moon"
    if let Some(d) = def {
        if !d.holiday_restriction.is_empty() {
            let key = format!("Econ_holiday_restriction_{}", d.holiday_restriction);
            out.push(schema.token(&key).cloned().unwrap_or_else(|| {
                format!(
                    "Holiday Restriction: {}",
                    d.holiday_restriction.replace('_', " ")
                )
            }));
        }
    }

    // equipped state: "Equipped: Scout Primary"
    for (class, slot) in &item.equipped {
        let class_label = match class_name(*class) {
            "" => format!("Class {class}"),
            name => name.to_string(),
        };
        let slot_label = match equip_slot_name(*slot) {
            "" => format!("Slot {slot}"),
            name => name.to_string(),
        };
        out.push(format!("Equipped: {class_label} {slot_label}"));
    }

    // unusual effect (attribute 134): "Unusual Effect: Burning Flames"
    if let Some(raw) = def_attr(134) {
        let stored = schema
            .attribute_def(134)
            .map(|d| d.stored_as_integer)
            .unwrap_or(false);
        let index = if stored { raw } else { f32::from_bits(raw) as u32 };
        if let Some(name) = schema.particle_effect_name(index) {
            let line = schema
                .token("Attrib_AttachedParticle")
                .map(|t| t.replace("%s1", &name))
                .unwrap_or_else(|| format!("Unusual Effect: {name}"));
            out.push(line.replace('★', "").trim().to_string());
        }
    }

    // Halloween spells (1004 - 1009). The game names the spell itself; the schema only
    // knows the effect, so the attribute name is the honest label here.
    for idx in attrs.spell_attrs.iter().flatten() {
        if attr(Some(*idx)).unwrap_or(0) == 0 {
            continue;
        }
        // the spell item that sets this attribute carries its name ("Halloween Spell:
        // Exorcism"), and its "_Attr" token is the short form the weapon tooltip uses
        let short = schema
            .spell_by_attr
            .get(idx)
            .and_then(|def| schema.get(*def))
            .map(|def| {
                let token = format!("{}_Attr", def.item_name.trim_start_matches('#'));
                schema
                    .token(&token)
                    .cloned()
                    .unwrap_or_else(|| {
                        schema
                            .display(def)
                            .trim_start_matches("Halloween Spell: ")
                            .to_string()
                    })
            })
            .or_else(|| schema.attr_name(*idx).map(|n| {
                n.trim_start_matches("SPELL: ")
                    .trim_start_matches("spell: ")
                    .to_string()
            }));
        if let Some(name) = short {
            out.push(format!(
                "HALLOWEEN: {} (SPELL ONLY ACTIVE DURING EVENT)",
                name.to_uppercase()
            ));
        }
    }

    // killstreak detail, named the way the game names it: the attributes carry only an
    // id, and st_tf_english.txt holds "Attrib_KillStreakEffect<id>" (killstreaker) and
    // "Attrib_KillStreakIdleEffect<id>" (sheen)
    if let Some(raw) = attr(Some(2013)) {
        if let Some(name) = killstreaker_name(schema, attr_number(raw)) {
            out.push(format!("KILLSTREAKER: {}", name.to_uppercase()));
        }
    }
    if let Some(raw) = attr(Some(2014)) {
        if let Some(name) = schema.token(&format!("Attrib_KillStreakIdleEffect{}", attr_number(raw)))
        {
            out.push(format!("SHEEN: {}", name.to_uppercase()));
        }
    }
    if attr_number(attr(attrs.killstreak_tier).unwrap_or(0)) > 0 {
        out.push("KILLSTREAKS ACTIVE".to_string());
    }

    // strange counters: 214 is the count, 292 says what it counts. 292 is a
    // kill_eater_score_types id (float bits, like all numeric attributes), so the label comes
    // from the same table the game uses - "Player Hits", "Ubers", "Buildings Destroyed".
    if let Some(n) = attr(attrs.kill_eater) {
        let kind = attr_number(attr(attrs.kill_eater_score).unwrap_or(0)) as u32;
        let label = schema
            .score_type_name(kind)
            .map(|s| s.to_uppercase())
            .unwrap_or_else(|| match kind {
                0 => "KILLS".to_string(),
                _ => "COUNT".to_string(),
            });
        out.push(format!("{label}: {}", thousands(n)));

        // strange decorated weapons carry the StatTrak module in the model
        if paintkit.is_some() && attr(Some(719)).is_some() {
            let rank = schema.strange_rank(n).unwrap_or_else(|| "Strange".to_string());
            out.push(format!("{rank} Stat Clock Attached"));
        }
    }

    // strange parts: the part's own defindex plus how much it has counted
    // slots are (count, score type): the score type names the part, the other one counts it
    for (count_attr, part_attr) in attrs.strange_parts.iter() {
        let Some(part_def) = attr(*part_attr) else { continue };
        if part_def == 0 {
            continue;
        }
        // attribute 380 carries the score type id, encoded as float bits like every other
        // numeric attribute: 1119617024 is 94.0, which is "KillEaterEvent_PlayersHit".
        let part_id = attr_number(part_def) as u32;
        let name = schema
            .score_type_name(part_id)
            .or_else(|| schema.get(part_id).map(|d| schema.display(d)))
            .unwrap_or_else(|| format!("#{part_id}"));
        // the schema calls every part "Strange Part: X"; the game prints just the X
        let short = name
            .trim_start_matches("STRANGE PART: ")
            .trim_start_matches("Strange Part: ")
            .to_uppercase();
        let count = attr(*count_attr).unwrap_or(0);
        out.push(format!("{short}: {}", thousands(count)));
    }

    // Every other visible attribute, with the schema's own description string. The
    // ones already printed above are skipped, exactly like the game's handled cases.
    let mut handled: HashSet<u32> = HashSet::new();
    handled.extend([
        134u32, 142, 153, 186, 187, 195, 211, 214, 228, 261, 292, 449, 701, 719, 725, 744,
        749, 834, 1004, 2013, 2014, 2025, 2027, 2028, 2031, 2053,
    ]);
    for idx in attrs.spell_attrs.iter().flatten() {
        handled.insert(*idx);
    }
    for (count, part) in attrs.strange_parts {
        if let Some(id) = count {
            handled.insert(id);
        }
        if let Some(id) = part {
            handled.insert(id);
        }
    }
    if let Some(id) = attrs.kill_eater {
        handled.insert(id);
    }
    if let Some(id) = attrs.kill_eater_score {
        handled.insert(id);
    }
    if let Some(id) = attrs.killstreak_tier {
        handled.insert(id);
    }
    if let Some(id) = attrs.marketable {
        handled.insert(id);
    }
    if let Some(id) = attrs.cannot_trade {
        handled.insert(id);
    }
    if let Some(id) = attrs.cannot_craft {
        handled.insert(id);
    }
    if let Some(id) = attrs.always_tradable {
        handled.insert(id);
    }
    if let Some(id) = attrs.tradable_after {
        handled.insert(id);
    }
    if let Some(id) = attrs.halloween_item {
        handled.insert(id);
    }

    let mut generic: Vec<(u32, u32, String)> = Vec::new(); // (effect type, attr id, line)
    for (id, raw) in &item.attributes {
        if handled.contains(id) {
            continue;
        }
        let Some(attribute) = schema.attribute_def(*id) else { continue };
        if attribute.hidden {
            continue;
        }
        if let Some(line) = schema.attribute_description(attribute, *raw) {
            generic.push((attribute.effect_type, *id, line));
        }
    }
    // the game's order: neutral, positive, negative, then by attribute index
    generic.sort_by_key(|(effect, id, _)| (*effect, *id));
    for (_, _, line) in generic {
        out.push(line);
    }

    // account-id attributes: gift giver and maker's mark (the persona name is not
    // available offline, so the account id is shown)
    if let Some(id) = def_attr(186) {
        let line = schema
            .token("Attrib_GifterAccountID")
            .map(|t| t.replace("%s1", &id.to_string()))
            .unwrap_or_else(|| format!("Gift from: {id}"));
        out.push(line.trim().to_string());
    }
    if let Some(id) = def_attr(228) {
        let line = schema
            .token("Attrib_MakersMark")
            .map(|t| t.replace("%s1", &id.to_string()))
            .unwrap_or_else(|| format!("Crafted by {id}"));
        out.push(line.trim().to_string());
    }

    // collection, item set and loot list, with this item marked
    if let Some(d) = def {
        if let Some(collection) = schema.collection_of(d) {
            out.push(schema.item_name_for_entry(&collection.name));
            for entry in &collection.items {
                let mark = if schema.entry_matches_def(entry, d) { ">> " } else { "" };
                out.push(format!("{mark}{}", schema.item_name_for_entry(entry)));
            }
        }
        let display = schema.display(d);
        if let Some(set) = schema.item_set_of(d, &display) {
            out.push(schema.item_name_for_entry(&set.name));
            for entry in &set.items {
                let mark = if entry == &display || schema.entry_matches_def(entry, d) {
                    ">> "
                } else {
                    ""
                };
                out.push(format!("{mark}{}", schema.item_name_for_entry(entry)));
            }
        }
        if !d.loot_list.is_empty() {
            if let Some(entries) = schema.loot_list(&d.loot_list) {
                out.push(format!("Loot List: {}", d.loot_list));
                for entry in entries {
                    let mark = if schema.entry_matches_def(entry, d) { ">> " } else { "" };
                    out.push(format!("{mark}{}", schema.item_name_for_entry(entry)));
                }
            }
        }
    }

    // Flags last, like the game: limited uses, in use, trade/craft state.
    let unlimited = schema
        .attr("unlimited quantity")
        .and_then(|id| attr(Some(id)));
    let is_tool = def.map(|d| d.is_tool()).unwrap_or(false);
    if unlimited.is_none() && item.quantity > 0 && (is_tool || item.quantity > 1) {
        let line = schema
            .token("Attrib_LimitedUse")
            .map(|t| t.replace("%s1", &item.quantity.to_string()))
            .unwrap_or_else(|| format!("This is a limited use item. Uses: {}", item.quantity));
        out.push(line);
    }
    if item.in_use {
        out.push(
            schema
                .token("Attrib_InUse")
                .cloned()
                .unwrap_or_else(|| "Currently In Use".to_string()),
        );
    }
    let cannot_trade = has(attrs.cannot_trade.unwrap_or(153));
    let cannot_craft = has(attrs.cannot_craft.unwrap_or(449));
    let flag_line = if cannot_trade && cannot_craft {
        schema
            .token("Attrib_CannotTradeOrCraft")
            .cloned()
            .unwrap_or_else(|| "Not Tradable, Marketable, or Usable in Crafting".to_string())
    } else if cannot_trade {
        schema
            .token("Attrib_CannotTrade")
            .cloned()
            .unwrap_or_else(|| "Not Tradable or Marketable".to_string())
    } else if cannot_craft {
        schema
            .token("Attrib_CannotCraft")
            .cloned()
            .unwrap_or_else(|| "Not Usable in Crafting".to_string())
    } else {
        String::new()
    };
    if !flag_line.is_empty() {
        out.push(flag_line);
    }

    // no duplicates and no blank lines: a tooltip is a list of distinct facts
    let mut seen = HashSet::new();
    out.retain(|line| !line.trim().is_empty() && seen.insert(line.clone()));
    out
}

pub fn apply(session: &mut Session, plan: &Plan) -> Result<String> {
    let pre = crate::backup::save(std::path::Path::new("backups"), &session.inv)?;
    let mut summary = format!("backup: {}\n", pre.display());

    // 250 per message (the GC takes the whole batch), and a short gap between batches.
    // 50 per chunk plus 400 ms of sleep meant a 4,000-item bag spent ~32 s asleep before
    // it even started verifying.
    let mut sent = 0usize;
    for chunk in plan.moves.chunks(250) {
        session.move_many(chunk)?;
        sent += chunk.len();
        summary.push_str(&format!("sent {sent}/{}\n", plan.moves.len()));
        std::thread::sleep(std::time::Duration::from_millis(60));
    }

    session.settle(std::time::Duration::from_millis(1500), std::time::Duration::from_secs(15));
    session.refresh(std::time::Duration::from_secs(30))?;

    let mut ok = 0;
    let mut wrong = Vec::new();
    // build the index once: `session.item()` is a linear scan, so asking it per position
    // made verifying a full bag quadratic
    let placed: std::collections::HashMap<u64, u32> = session
        .inv
        .items
        .iter()
        .map(|i| (i.id, i.position))
        .collect();
    for (slot, id) in &plan.desired {
        match placed.get(id) {
            Some(pos) if pos == slot => ok += 1,
            Some(pos) => wrong.push((*id, *slot, *pos)),
            None => wrong.push((*id, *slot, 0)),
        }
    }
    summary.push_str(&format!("verified {ok}/{} in place", plan.desired.len()));
    if !wrong.is_empty() {
        summary.push_str(&format!("\n{} item(s) did not land", wrong.len()));
        for (id, want, got) in wrong.iter().take(5) {
            summary.push_str(&format!("\n  {id}: wanted {want}, got {got}"));
        }
    }
    Ok(summary)
}

/// TF2 quality colours, for the grid.
pub fn quality_color(quality: u32) -> (u8, u8, u8) {
    // Matches tf2_enum::Quality and the palette in ui.rs::quality_color.
    match quality {
        0 => (178, 178, 178),   // Normal
        1 => (77, 116, 85),     // Genuine
        3 => (71, 98, 145),     // Vintage
        5 => (134, 80, 172),    // Unusual
        6 => (255, 215, 0),     // Unique - gold
        7 => (112, 176, 74),    // Community
        8 => (165, 15, 121),    // Valve
        9 => (112, 176, 74),    // Self-Made
        10 => (71, 98, 145),    // Customized
        11 => (207, 106, 50),   // Strange
        12 => (134, 80, 172),   // Completed
        13 => (56, 243, 171),   // Haunted
        14 => (170, 0, 0),      // Collector's
        15 => (250, 250, 250),  // Decorated Weapon
        _ => (140, 140, 140),
    }
}

#[cfg(test)]
mod info_tests {
    use super::*;

    fn raw(def_index: u32, level: u32, attrs: Vec<(u32, u32)>) -> crate::inventory::Item {
        crate::inventory::Item {
            id: 1,
            position: 1,
            inventory: 0,
            def_index,
            quality: 11, // strange
            level,
            quantity: 1,
            flags: 0,
            origin: 0,
            in_use: false,
            style: 0,
            custom_name: String::new(),
            custom_desc: String::new(),
            attributes: attrs,
            equipped: Vec::new(),
            is_new: false,
        }
    }

    /// The tooltip has to read like the game: level + type first, then the strange
    /// counters and strange parts.
    #[test]
    fn info_lines_read_like_the_game() {
        let Ok(schema) = load_cached_schema() else {
            return; // schema cache not present on this machine
        };
        let attrs = rules::AttrIds::from_schema(&schema);

        // Sniper Rifle (def 14), strange, 1234 kills, one strange part: 380 names the part
        // (6003 = Scouts Killed) and 379 counts it (55)
        let item = raw(14, 1, vec![(214, 1234), (292, 0), (379, 55), (380, 6003)]);
        let lines = info_lines(&schema, &item, &attrs, schema.get(14));
        println!("{lines:#?}");

        assert!(
            !lines.iter().any(|l| l.starts_with("LEVEL")),
            "a strange rank line replaces the level line: {lines:?}"
        );
        assert!(
            lines.iter().any(|l| l == "KILLS: 1,234"),
            "counters are grouped like the game: {lines:?}"
        );
        assert!(
            lines.iter().any(|l| l.ends_with(": 55")),
            "the strange part count is shown: {lines:?}"
        );
    }

    /// A custom description replaces the schema description (it is not appended), and is
    /// quoted the way the game prints it. A custom name belongs in the title only.
    #[test]
    fn a_custom_description_replaces_the_schema_description() {
        let Ok(schema) = load_cached_schema() else {
            return;
        };
        let attrs = rules::AttrIds::from_schema(&schema);
        let mut item = raw(14, 1, vec![]);
        item.custom_name = "Classfied".into();
        item.custom_desc = "Why is the pistol fully automatic?".into();
        let desc = item_description(&schema, schema.get(14), &item);
        assert_eq!(desc, "\"Why is the pistol fully automatic?\"");
        let lines = info_lines(&schema, &item, &attrs, schema.get(14));
        assert!(
            !lines.iter().any(|l| l.contains("Why is the pistol fully automatic?")),
            "the description is a field, not an info line: {lines:?}"
        );
        assert!(
            !lines.iter().any(|l| l == "\"Classfied\""),
            "the name belongs in the title, not twice: {lines:?}"
        );
    }
    /// Killstreaker and sheen names come straight from the game's own localisation strings.
    #[test]
    fn killstreaker_and_sheen_are_named_like_the_game() {
        let Ok(schema) = load_cached_schema() else {
            return;
        };
        let attrs = rules::AttrIds::from_schema(&schema);
        // 2013 = killstreaker 2008 = Hypno-Beam, 2014 = sheen 3 = Manndarin, 2025 = tier
        let item = raw(14, 1, vec![(2013, 2008), (2014, 3), (2025, 2)]);
        let lines = info_lines(&schema, &item, &attrs, schema.get(14));
        println!("{lines:#?}");
        assert!(
            lines.iter().any(|l| l == "KILLSTREAKER: HYPNO-BEAM"),
            "{lines:?}"
        );
        assert!(lines.iter().any(|l| l == "SHEEN: MANNDARIN"), "{lines:?}");
        assert!(lines.iter().any(|l| l == "KILLSTREAKS ACTIVE"), "{lines:?}");
    }

    /// Metal, keys and tokens must read the way the game labels them.
    #[test]
    fn craft_items_and_keys_are_named_like_the_game() {
        let Ok(schema) = load_cached_schema() else {
            return;
        };
        let mut got = Vec::new();
        for def in [5000u32, 5001, 5002, 5003, 5021, 5022, 5023, 570, 5041, 5045] {
            if let Some(d) = schema.get(def) {
                got.push(format!("{def} = {}", schema.display(d)));
            }
        }
        println!("{got:#?}");
        assert!(got.contains(&"5002 = Refined Metal".to_string()), "{got:?}");
        assert!(
            got.contains(&"5021 = Mann Co. Supply Crate Key".to_string()),
            "{got:?}"
        );
        assert!(got.contains(&"5000 = Scrap Metal".to_string()), "{got:?}");
    }

    /// Crates keep their series in the game's own words: "Mann Co. Supply Crate Series #83".
    #[test]
    fn crates_carry_their_series_number() {
        let Ok(schema) = load_cached_schema() else {
            return;
        };
        let attrs = rules::AttrIds::from_schema(&schema);
        let crate_item = raw(5022, 1, vec![(187, 83)]);
        let c = rules::classify(&crate_item, &schema, &attrs);
        let name = name_with_series(&c.name, c.kind, &crate_item);
        assert_eq!(name, "Mann Co. Supply Crate Series #83");
        // a crate with no series keeps the plain name
        let plain = raw(5022, 1, vec![]);
        let c = rules::classify(&plain, &schema, &attrs);
        assert!(!name_with_series(&c.name, c.kind, &plain).contains('#'));
        // "hide crate series number" suppresses it
        let hidden = raw(5022, 1, vec![(187, 83), (744, 1)]);
        assert_eq!(name_with_series("Mann Co. Supply Crate", Kind::Crate, &hidden), "Mann Co. Supply Crate");
    }

    /// Audit every def the schema knows and list names that do not look like the game's.
    #[test]
    fn audit_names() {
        let Ok(schema) = load_cached_schema() else {
            return;
        };
        let mut bad = Vec::new();
        for (defindex, def) in schema.items.iter() {
            let name = schema.display(def);
            let suspicious = name.is_empty()
                || name.starts_with('#')
                || name.contains('_')
                || name.starts_with("Upgradeable")
                || name.starts_with("Craft Bar")
                || name.starts_with("Level ")
                || name.starts_with("TF_")
                || name == def.key;
            if suspicious {
                bad.push(format!("{defindex}: {name} | item_name={} name={}", def.item_name, def.name));
            }
        }
        bad.sort();
        println!("SUSPICIOUS {} of {}", bad.len(), schema.items.len());
        for line in bad.iter().take(40) {
            println!("  {line}");
        }
    }

    /// The name has to read like the game:
    /// `[Quality][Festivized][Killstreak][Australium][Duck] Base[ Series #N][ #craft]`.
    #[test]
    fn names_carry_the_game_prefixes() {
        let strange = raw(13, 1, vec![]);
        assert_eq!(qualified_name("Scattergun", 11, &strange, None), "Strange Scattergun");
        let unusual = raw(13, 1, vec![]);
        assert_eq!(qualified_name("Team Captain", 5, &unusual, None), "Unusual Team Captain");
        let plain = raw(13, 1, vec![]);
        assert_eq!(qualified_name("Scattergun", 6, &plain, None), "Scattergun");

        // the strange rank replaces the "Strange" quality word
        assert_eq!(
            qualified_name("Rocket Launcher", 11, &strange, Some("Hale's Own")),
            "Hale's Own Rocket Launcher"
        );
        // Strange Unusual: the rank goes before the quality
        assert_eq!(
            qualified_name("Team Captain", 5, &unusual, Some("Hale's Own")),
            "Hale's Own Unusual Team Captain"
        );

        // the game's order: quality, festivized, killstreak, australium
        let stacked = raw(13, 1, vec![(2027, 1), (2053, 1), (2025, 3)]);
        assert_eq!(
            qualified_name("Scattergun", 11, &stacked, None),
            "Strange Festivized Professional Killstreak Australium Scattergun"
        );
        // sheen/eyes attributes promote the tier
        let specialized = raw(13, 1, vec![(2014, 1)]);
        assert_eq!(
            qualified_name("Scattergun", 11, &specialized, None),
            "Strange Specialized Killstreak Scattergun"
        );

        // a paintkit item never says "Decorated"
        let painted = raw(13, 1, vec![(834, 1)]);
        assert_eq!(qualified_name("Scattergun", 15, &painted, None), "Scattergun");

        // craft numbers are a suffix, after the series
        let crafted = raw(13, 1, vec![(229, 5)]);
        assert_eq!(qualified_name("Scattergun", 6, &crafted, None), "Scattergun #5");
        // ... but only for the first 100
        let late = raw(13, 1, vec![(229, 101)]);
        assert_eq!(qualified_name("Scattergun", 6, &late, None), "Scattergun");
    }

    /// Real-data name audit: every def in the live bag (dump.json) must have a sane name.
    #[test]
    fn names_for_the_real_bag() {
        let Ok(schema) = load_cached_schema() else { return };
        let Ok(raw) = std::fs::read_to_string("../../_release/dump.json") else {
            return;
        };
        let raw = raw.replace(",\n]", "\n]");
        let parsed: serde_json::Value = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(_) => return,
        };
        let mut seen: std::collections::BTreeMap<u32, String> = Default::default();
        for item in parsed["items"].as_array().cloned().unwrap_or_default() {
            let Some(def) = item["def"].as_u64() else { continue };
            let def = def as u32;
            if seen.contains_key(&def) {
                continue;
            }
            if let Some(d) = schema.get(def) {
                seen.insert(def, schema.display(d));
            }
        }
        let mut bad = Vec::new();
        for (def, name) in &seen {
            if name.is_empty() || name.starts_with('#') || name.contains('_') {
                bad.push(format!("{def} = {name}"));
            }
        }
        println!("distinct defs: {}  suspicious: {}", seen.len(), bad.len());
        for line in seen.iter() {
            println!("  {} = {}", line.0, line.1);
        }
        assert!(bad.is_empty(), "{bad:?}");
    }


    #[test]
    fn probe_token_paths() {
        let paths = token_paths();
        println!("{} paths", paths.len());
        for p in paths.iter().take(3) {
            let first = std::fs::read(p).map(|b| b[..4.min(b.len())].to_vec()).unwrap_or_default();
            println!("  {} exists={} first={:?}", p.display(), p.exists(), first);
        }
    }

    #[test]
    fn probe_def_37() {
        let Ok(schema) = load_cached_schema() else { return };
        for d in [1984u32, 1983, 1985, 2008] {
            if let Some(def) = schema.get(d) {
                println!("def {d} = {:?}", schema.display(def));
            } else {
                println!("def {d} = missing");
            }
        }
        if let Some(d) = schema.get(37) {
            println!("display   = {:?}", schema.display(d));
        }
        if let Some(d) = schema.get(39) {
            println!("flaregun  = {:?}", schema.display(d));
            println!("  prefabs = {:?}", d.prefabs);
            println!("  name    = {:?} item_name = {:?} proper={}", d.name, d.item_name, d.propername);
            for p in &d.prefabs {
                println!("  prefab {p} -> {:?}", schema.by_key.get(p));
            }
        }
    }

    /// Names with accents have to survive the localisation file, and Valve's internal
    /// "Achievement" labels must never reach the tooltip.
    #[test]
    fn accented_and_achievement_names_are_clean() {
        let Ok(schema) = load_cached_schema() else {
            return;
        };
        if let Some(d) = schema.get(37) {
            assert_eq!(schema.display(d), "The Übersaw");
        }
        if let Some(d) = schema.get(39) {
            assert_eq!(schema.display(d), "The Flare Gun");
        }
        // no double-encoded sequences anywhere in the bag's names
        let Ok(raw) = std::fs::read_to_string("../../_release/dump.json") else {
            return;
        };
        let raw = raw.replace(",
]", "
]");
        let parsed: serde_json::Value = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(_) => return,
        };
        for item in parsed["items"].as_array().cloned().unwrap_or_default() {
            let Some(def) = item["def"].as_u64() else { continue };
            if let Some(d) = schema.get(def as u32) {
                let name = schema.display(d);
                assert!(
                    !name.contains('Ã') && !name.contains('Â'),
                    "{def} = {name} is mojibake"
                );
            }
        }
    }

    /// The one real killstreak weapon in the live bag has to read exactly like the game.
    #[test]
    fn real_killstreak_weapon_reads_like_the_game() {
        let Ok(schema) = load_cached_schema() else { return };
        let attrs = rules::AttrIds::from_schema(&schema);
        let item = raw(201, 1, vec![(2013, 1157300224), (2014, 1077936128), (2025, 1077936128)]);
        let lines = info_lines(&schema, &item, &attrs, schema.get(201));
        println!("{lines:#?}");
        assert!(
            lines.iter().any(|l| l == "KILLSTREAKER: HYPNO-BEAM"),
            "{lines:?}"
        );
        assert!(lines.iter().any(|l| l == "SHEEN: MANNDARIN"), "{lines:?}");
        assert!(lines.iter().any(|l| l == "KILLSTREAKS ACTIVE"), "{lines:?}");
    }

    /// A spell prints like the game: "HALLOWEEN: EXORCISM (SPELL ONLY ACTIVE DURING EVENT)".
    #[test]
    fn spell_names_use_the_spell_item() {
        let Ok(schema) = load_cached_schema() else { return };
        let attrs = rules::AttrIds::from_schema(&schema);
        // 1009 = Halloween death ghosts, the attribute Exorcism sets
        let item = raw(201, 1, vec![(1009, 1)]);
        let lines = info_lines(&schema, &item, &attrs, schema.get(201));
        println!("{lines:#?}");
        assert!(
            lines
                .iter()
                .any(|l| l == "HALLOWEEN: EXORCISM (SPELL ONLY ACTIVE DURING EVENT)"),
            "{lines:?}"
        );
    }

    /// The Soul Gargoyle's definition carries `"cannot trade" 1` and `"never craftable" 1` as
    /// static attrs - that is where its Steam tags come from, not from per-item attributes.
    #[test]
    fn static_attrs_decide_the_tags() {
        let Ok(schema) = load_cached_schema() else { return };
        let attrs = rules::AttrIds::from_schema(&schema);
        let tool = raw(5826, 1, vec![(214, 13656)]);
        let c = rules::classify(&tool, &schema, &attrs);
        println!("soul gargoyle: craft={:?} trade={:?} mkt={:?}", c.craftable, c.tradable, c.marketable);
        assert_eq!(c.tradable, Some(false), "static 'cannot trade' 1");
        assert_eq!(c.craftable, Some(false), "static 'never craftable' 1");

        // a stock weapon has a recipe and no blockers
        let gun = raw(201, 1, vec![]);
        assert_eq!(rules::classify(&gun, &schema, &attrs).craftable, Some(true));

        // a case has craft_class supply_crate, which is not a recipe
        let case = raw(5978, 1, vec![]);
        let c = rules::classify(&case, &schema, &attrs);
        println!("case: craft={:?}", c.craftable);
        assert_eq!(c.craftable, Some(false), "crates cannot be crafted");
    }

    /// Print the three flags for every distinct def in the live bag, so wrong ones stand out.
    #[test]
    fn flags_for_the_real_bag() {
        let Ok(schema) = load_cached_schema() else { return };
        let attrs = rules::AttrIds::from_schema(&schema);
        let Ok(raw) = std::fs::read_to_string("../../_release/dump.json") else { return };
        let raw = raw.replace(",
]", "
]");
        let parsed: serde_json::Value = match serde_json::from_str(&raw) { Ok(v) => v, Err(_) => return };
        let mut seen: std::collections::BTreeMap<u32, String> = Default::default();
        for item in parsed["items"].as_array().cloned().unwrap_or_default() {
            let def = item["def"].as_u64().unwrap_or(0) as u32;
            let attrs_list: Vec<(u32, u32)> = item["attrs"].as_array().cloned().unwrap_or_default()
                .iter().filter_map(|a| Some((a[0].as_u64()? as u32, a[1].as_u64()? as u32))).collect();
            let mut it = rawitem(def, attrs_list);
            it.quality = item["quality"].as_u64().unwrap_or(6) as u32;
            let c = rules::classify(&it, &schema, &attrs);
            seen.entry(def).or_insert_with(|| format!(
                "{:22} craft={:?} trade={:?} mkt={:?}",
                c.name, c.craftable, c.tradable, c.marketable
            ));
        }
        for (def, line) in &seen { println!("{def:>6} {line}"); }
    }

    fn rawitem(def: u32, attrs: Vec<(u32, u32)>) -> crate::inventory::Item {
        crate::inventory::Item {
            id: 1, position: 1, inventory: 0, def_index: def, quality: 6, level: 1,
            quantity: 1, flags: 0, origin: 0, in_use: false, style: 0,
            custom_name: String::new(),
            custom_desc: String::new(),
            attributes: attrs,
            equipped: Vec::new(),
            is_new: false,
        }
    }

    #[test]
    fn icon_urls_parse_and_upgrade_to_https() {
        let body = r#"{"result":{"items":[{"defindex":5002,"image_url":"http://media.steampowered.com/apps/440/icons/a.png"},{"defindex":7,"image_url":""},{"defindex":9}]}}"#;
        let urls = parse_icon_urls(body);
        assert_eq!(
            urls.get(&5002).map(String::as_str),
            Some("https://media.steampowered.com/apps/440/icons/a.png")
        );
        assert!(!urls.contains_key(&7));
        assert!(!urls.contains_key(&9));
    }

    /// With no .txt on disk the names must still come out right, straight from the VPK.
    #[test]
    fn names_can_come_from_the_vpk() {
        std::env::set_var("TF_NAMES_FROM_VPK", "1");
        let schema = load_cached_schema();
        std::env::remove_var("TF_NAMES_FROM_VPK");
        let Ok(schema) = schema else { return };
        if let Some(d) = schema.get(5002) {
            println!("5002 = {:?}", schema.display(d));
            assert_eq!(schema.display(d), "Refined Metal");
        }
        if let Some(d) = schema.get(5021) {
            println!("5021 = {:?}", schema.display(d));
            assert_eq!(schema.display(d), "Mann Co. Supply Crate Key");
        }
    }

    /// 13,656 kills is past the last step in item_levels.KillEaterRank, so Hale's Own.
    #[test]
    fn strange_ranks_match_the_game_table() {
        let Ok(schema) = load_cached_schema() else { return };
        println!("steps: {:?}", schema.kill_eater_ranks);
        for (kills, want) in [(0u32, "Strange"), (12, "Unremarkable"), (300, "Spectacularly Lethal"), (13656, "Hale's Own")] {
            let got = schema.strange_rank(kills).unwrap_or_default();
            println!("{kills} -> {got}");
            assert_eq!(got, want);
        }
    }

    /// The live pistol: (379, 7506) counts, (380, 1119617024). Attribute 380 is float bits
    /// for 94.0, the score type "KillEaterEvent_PlayersHit" - "Player Hits: 7,506".
    #[test]
    fn strange_part_ids_resolve_to_their_names() {
        let Ok(schema) = load_cached_schema() else { return };
        let attrs = rules::AttrIds::from_schema(&schema);
        let item = raw(201, 1, vec![(379, 7506), (380, 1119617024)]);
        let lines = info_lines(&schema, &item, &attrs, schema.get(201));
        println!("{lines:#?}");
        assert!(
            lines.iter().any(|l| l.starts_with("PLAYER HITS: 7,506")),
            "{lines:?}"
        );
    }

    /// The main counter's label is a score type too: 292 = 1 is "Ubers", not "COUNT".
    #[test]
    fn strange_counter_labels_come_from_the_score_table() {
        let Ok(schema) = load_cached_schema() else { return };
        let attrs = rules::AttrIds::from_schema(&schema);
        let ubers = raw(2, 1, vec![(214, 42), (292, 1)]);
        let lines = info_lines(&schema, &ubers, &attrs, schema.get(2));
        println!("{lines:#?}");
        assert!(lines.iter().any(|l| l == "ÜBERS: 42"), "{lines:?}");
    }

    fn load_tokens(schema: &mut Schema) {
        let tokens = r#"
        "lang"
        {
            "Tokens"
            {
                "Attrib_Neutral" "neutral %s1"
                "Attrib_Positive" "positive %s1"
                "Attrib_Negative" "negative %s1"
                "Econ_Paint_Name" "Paint Color: %s1"
                "Econ_Style_Desc" "Style: %s1"
                "Attrib_GifterAccountID" "Gift from: %s1"
                "Attrib_MakersMark" "Crafted by %s1"
            }
        }
        "#;
        schema.load_tokens_bytes(tokens.as_bytes()).unwrap();
    }

    /// A generic visible attribute renders from the schema's own description string,
    /// with %s1 filled by the formatted value.
    #[test]
    fn generic_positive_attribute_renders() {
        let Ok(schema) = load_cached_schema() else { return };
        let attrs = rules::AttrIds::from_schema(&schema);
        // damage bonus (2) = +25%: 1.25 as float bits
        let item = raw(13, 1, vec![(2, 1.25f32.to_bits())]);
        let lines = info_lines(&schema, &item, &attrs, schema.get(13));
        println!("{lines:#?}");
        assert!(
            lines.iter().any(|l| l.contains("damage bonus") && l.contains("25")),
            "the positive attribute line is missing: {lines:?}"
        );
    }

    /// The game prints neutral attributes first, then positive, then negative,
    /// regardless of the order the GC sent them in.
    #[test]
    fn generic_attributes_sort_neutral_positive_negative() {
        let text = r##"
        "items_game"
        {
            "items" { }
            "attributes"
            {
                "10" { "name" "neutral test" "description_string" "#Attrib_Neutral" "description_format" "value_is_additive" "hidden" "0" "effect_type" "neutral" "stored_as_integer" "0" }
                "20" { "name" "positive test" "description_string" "#Attrib_Positive" "description_format" "value_is_additive" "hidden" "0" "effect_type" "positive" "stored_as_integer" "0" }
                "30" { "name" "negative test" "description_string" "#Attrib_Negative" "description_format" "value_is_additive" "hidden" "0" "effect_type" "negative" "stored_as_integer" "0" }
            }
        }
        "##;
        let mut schema = Schema::from_text(text).unwrap();
        load_tokens(&mut schema);
        let attrs = rules::AttrIds::from_schema(&schema);
        // deliberately reversed input order
        let item = raw(13, 1, vec![(30, 3), (20, 2), (10, 1)]);
        let lines = info_lines(&schema, &item, &attrs, None);
        println!("{lines:#?}");
        let pos = |needle: &str| lines.iter().position(|l| l.starts_with(needle)).unwrap();
        assert!(pos("neutral") < pos("positive"), "{lines:?}");
        assert!(pos("positive") < pos("negative"), "{lines:?}");
    }

    /// Equipped state from the GC becomes a readable tooltip line.
    #[test]
    fn equipped_state_is_named() {
        let Ok(schema) = load_cached_schema() else { return };
        let attrs = rules::AttrIds::from_schema(&schema);
        let mut item = raw(13, 1, vec![]);
        item.equipped = vec![(1, 0), (9, 2)];
        let lines = info_lines(&schema, &item, &attrs, schema.get(13));
        assert!(lines.iter().any(|l| l == "Equipped: Scout Primary"), "{lines:?}");
        assert!(lines.iter().any(|l| l == "Equipped: Spy Melee"), "{lines:?}");
    }

    /// Wear is one bucket: the name, tooltip and icon URL all read the same number.
    #[test]
    fn wear_bucket_drives_the_label() {
        let text = r##"
        "items_game"
        {
            "items" { }
            "attributes"
            {
                "749" { "name" "texture_wear_default" "hidden" "1" "stored_as_integer" "0" }
            }
        }
        "##;
        let schema = Schema::from_text(text).unwrap();
        let mut item = raw(13, 1, vec![(749, 0.04f32.to_bits())]);
        let bucket = wear_name(&item, &schema);
        assert_eq!(bucket, Some(1));
        assert_eq!(wear_label(bucket), "Factory New");
        item.attributes = vec![(749, 0.5f32.to_bits())];
        assert_eq!(wear_label(wear_name(&item, &schema)), "Battle Scarred");
        // no wear attribute at all -> no bucket
        item.attributes.clear();
        assert_eq!(wear_name(&item, &schema), None);
        assert_eq!(wear_label(None), "");
    }

    /// Paint targets come from the schema, are sorted by name and have no duplicate
    /// defindexes. The paintkit tool itself is never offered.
    #[test]
    fn paint_targets_are_sorted_and_unique() {
        let text = r##"
        "items_game"
        {
            "items"
            {
                "100" { "name" "Bravo" "prefab" "paintkit_weapon" }
                "101" { "name" "Alpha" "prefab" "paintkit_weapon" }
                "102" { "name" "Paint Tool" "item_class" "tool" "prefab" "paintkit_tool" }
                "103" { "name" "Plain Item" }
                "paintkit_weapon" { "capabilities" { "can_apply_paintkit" "1" } }
                "paintkit_tool" { "item_class" "tool" }
            }
        }
        "##;
        let schema = Schema::from_text(text).unwrap();
        let targets = schema.paint_targets();
        println!("{targets:?}");
        assert_eq!(targets, vec![(101, "Alpha".to_string()), (100, "Bravo".to_string())]);
        let mut ids: Vec<u32> = targets.iter().map(|(id, _)| *id).collect();
        ids.dedup();
        assert_eq!(ids.len(), targets.len(), "no duplicate defindexes");
        let mut names: Vec<&String> = targets.iter().map(|(_, name)| name).collect();
        let sorted = names.clone();
        names.sort();
        assert_eq!(names, sorted, "sorted by name");
    }
}
