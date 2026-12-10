//! TF2 backpack sorter — GC client over the local Steam session.
//!
//!   tf2-sorter status
//!   tf2-sorter dump [page]
//!   tf2-sorter move <item_id> <position>
//!   tf2-sorter swap <item_a> <item_b>
//!   tf2-sorter plan-demo
//!
//! Steam must be running and logged in; TF2 must be closed.

mod actions;
mod backup;
mod community;
mod crafting;
mod editor;
mod gc;
mod icons;
mod inventory;
mod layout;
mod pipeline;
mod planned;
mod planner;
mod proto;
mod rules;
mod schema;
mod session;
mod settings;
mod ui;
mod vdf;
mod vpk;
mod vtf;
mod wire;

use anyhow::{bail, Result};
use inventory::Inventory;
use planner::{plan, simulate};
use session::Session;
use std::collections::BTreeMap;
use std::time::Duration;

// Override with STEAM_API_DLL; the default is the usual 64-bit install location.
const DEFAULT_DLL: &str =
    "C:/Program Files (x86)/Steam/steamapps/common/Team Fortress 2/bin/x64/steam_api64.dll";
const BACKUP_DIR: &str = "backups";


/// Steam is very often not on C:. Probe every drive for the usual library layouts and use
/// the first `steam_api64.dll` that exists; `STEAM_API_DLL` still wins over all of this.
/// Cached, because the icon code asks for the game folder on every request.
fn find_steam_api_dll() -> Option<std::path::PathBuf> {
    static FOUND: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    FOUND
        .get_or_init(|| {
            let mut candidates: Vec<std::path::PathBuf> = Vec::new();
            for drive in 'C'..='Z' {
                for prefix in [
                    "Steam",
                    "SteamLibrary",
                    "Program Files (x86)/Steam",
                    "Program Files/Steam",
                    "Games/Steam",
                ] {
                    candidates.push(
                        format!(
                            "{drive}:/{prefix}/steamapps/common/Team Fortress 2/bin/x64/steam_api64.dll"
                        )
                        .into(),
                    );
                }
            }
            candidates.into_iter().find(|p| p.exists())
        })
        .clone()
}

pub fn dll_path() -> String {
    std::env::var("STEAM_API_DLL").unwrap_or_else(|_| {
        if let Some(found) = find_steam_api_dll() {
            return found.display().to_string();
        }
        DEFAULT_DLL.to_string()
    })
}

fn open_session() -> Result<Session> {
    // One GC session per account: a CLI command racing the GUI is the main cause of
    // lost messages. Hold the same guard the window uses for the whole CLI process.
    let guard = std::net::TcpListener::bind("127.0.0.1:45990")
        .map_err(|_| anyhow::anyhow!("TF2 Sorter is already running (GUI or another command)"))?;
    std::mem::forget(guard);
    let mut session = Session::open(&dll_path())?;
    session.load_backpack(Duration::from_secs(40))?;
    Ok(session)
}

fn current_slots(inv: &Inventory) -> BTreeMap<u32, u64> {
    inv.items
        .iter()
        .filter(|i| i.position > 0)
        .map(|i| (i.position, i.id))
        .collect()
}

fn print_status(session: &Session) {
    let inv = &session.inv;
    println!("steamid      {}", inv.steam_id);
    println!("GC version   {}", session.version);
    println!("items        {}", inv.items.len());
    println!("slots        {}  ({} pages)", inv.slots, inv.pages());
    println!("conflicts    {}", inv.conflicts().len());
    println!("unplaced     {}", inv.unplaced().len());
    if let Some(url) = &session.schema_url {
        println!("schema url   {url}");
    }
    let conflicts = inv.conflicts();
    if !conflicts.is_empty() {
        println!("conflict slots: {conflicts:?}");
    }
    let unplaced = inv.unplaced();
    if !unplaced.is_empty() {
        println!("unplaced ids: {:?}", unplaced.iter().map(|i| i.id).collect::<Vec<_>>());
    }
}

fn verify(session: &mut Session, expected: &[(u64, u32)], label: &str) -> Result<bool> {
    session.settle(Duration::from_millis(1500), Duration::from_secs(10));
    session.refresh(Duration::from_secs(20))?;
    let mut ok = true;
    for (id, want) in expected {
        match session.item(*id) {
            Some(item) if item.position == *want => {
                println!("  {label}: item {id} at {} OK", item.position);
            }
            Some(item) => {
                println!("  {label}: item {id} at {} (wanted {want}) FAILED", item.position);
                ok = false;
            }
            None => {
                println!("  {label}: item {id} MISSING");
                ok = false;
            }
        }
    }
    Ok(ok)
}

fn cmd_status() -> Result<()> {
    let session = open_session()?;
    print_status(&session);
    Ok(())
}

fn cmd_dump(page: u32) -> Result<()> {
    let session = open_session()?;
    print_status(&session);
    println!();
    println!("{}", inventory::render_page(&session.inv, page));
    Ok(())
}

fn cmd_move(item_id: u64, position: u32) -> Result<()> {
    let mut session = open_session()?;
    let before = session
        .item(item_id)
        .map(|i| i.position)
        .ok_or_else(|| anyhow::anyhow!("item {item_id} is not in the backpack"))?;
    println!("moving {item_id}: {before} -> {position}");
    session.move_one(item_id, position)?;
    let ok = verify(&mut session, &[(item_id, position)], "move")?;
    println!("{}", if ok { "MOVE OK" } else { "MOVE FAILED" });
    if !ok {
        bail!("verification failed");
    }
    Ok(())
}

fn cmd_swap(a: u64, b: u64) -> Result<()> {
    let mut session = open_session()?;
    let pos_a = session
        .item(a)
        .map(|i| i.position)
        .ok_or_else(|| anyhow::anyhow!("item {a} not found"))?;
    let pos_b = session
        .item(b)
        .map(|i| i.position)
        .ok_or_else(|| anyhow::anyhow!("item {b} not found"))?;
    if pos_a == pos_b {
        bail!("items already share a slot");
    }

    let current = current_slots(&session.inv);
    let mut desired = BTreeMap::new();
    desired.insert(pos_a, b);
    desired.insert(pos_b, a);

    let moves = plan(&current, &desired, session.inv.slots)?;
    simulate(&current, &moves, session.inv.slots)?; // refuse to send a colliding plan
    println!("plan for swap ({a} <-> {b}): {moves:?}");

    session.move_many(&moves)?;
    let ok = verify(&mut session, &[(a, pos_b), (b, pos_a)], "swap")?;
    println!("{}", if ok { "SWAP OK" } else { "SWAP FAILED" });
    if !ok {
        bail!("verification failed");
    }
    Ok(())
}

/// Dry run: plan a reversal of the first 10 occupied slots and prove it by simulation.
fn cmd_plan_demo() -> Result<()> {
    let session = open_session()?;
    let current = current_slots(&session.inv);
    let slots: Vec<u32> = current.keys().copied().take(10).collect();
    if slots.len() < 4 {
        bail!("not enough items for a demo");
    }
    let mut desired = BTreeMap::new();
    for (i, slot) in slots.iter().enumerate() {
        let mirror = slots[slots.len() - 1 - i];
        desired.insert(*slot, current[&mirror]);
    }

    let moves = plan(&current, &desired, session.inv.slots)?;
    let end = simulate(&current, &moves, session.inv.slots)?;
    for (slot, item) in &desired {
        assert_eq!(end.get(slot), Some(item), "simulated layout mismatch");
    }
    println!("planned {} moves for a 10-item reversal", moves.len());
    println!("simulation: every move landed in a free slot, final layout matches target");
    println!("first 6 moves: {:?}", &moves[..moves.len().min(6)]);
    Ok(())
}

/// Download/parse the schema and classify the first N inventory items.
fn cmd_classify(limit: usize) -> Result<()> {
    let session = open_session()?;
    let schema = load_schema(&session)?;

    println!(
        "schema: {} item defs, {} attribute names, {} qualities",
        schema.items.len(),
        schema.attributes.len(),
        schema.qualities.len()
    );

    let mut shown = 0;
    for item in session.inv.items.iter().filter(|i| i.position > 0).take(limit) {
        match schema.get(item.def_index) {
            Some(def) => {
                let mut flags = Vec::new();
                if def.is_weapon() {
                    flags.push("weapon");
                }
                if def.is_cosmetic() {
                    flags.push("cosmetic");
                }
                if def.is_crate() {
                    flags.push("crate");
                }
                if def.is_tool() {
                    flags.push("tool");
                }
                if def.is_halloween_only() {
                    flags.push("HALLOWEEN");
                }
                println!(
                    "{:>4} {:<24} {:<9} {:<28} {:<12} q={:<8} {}",
                    item.position,
                    schema.name_of(def),
                    def.slot_label(),
                    def.item_class,
                    def.class_label(),
                    schema.quality_name(item.quality),
                    flags.join(",")
                );
            }
            None => println!(
                "{:>4} <def {} not in schema>",
                item.position, item.def_index
            ),
        }
        shown += 1;
    }
    println!("classified {shown} items");
    Ok(())
}

/// Load the schema (+ localization) for the current GC session.
fn load_schema(session: &Session) -> Result<schema::Schema> {
    pipeline::load_schema(session)
}

/// Build a full sort plan and optionally apply it.
fn cmd_sort(apply: bool, show_unsorted: bool) -> Result<()> {
    let mut session = open_session()?;
    let schema = load_schema(&session)?;
    let attrs = rules::AttrIds::from_schema(&schema);
    let ruleset = rules::default_ruleset();

    // classify
    let mut classified: Vec<rules::Classified> = session
        .inv
        .items
        .iter()
        .filter(|i| i.position > 0)
        .map(|i| rules::classify(i, &schema, &attrs))
        .collect();

    // The schema has no entry at all for some defindexes; the item server still
    // renders them, so borrow names/types from the public community inventory.
    match community::Names::fetch(session.inv.steam_id) {
        Ok(names) => {
            let mut patched = 0;
            for c in classified.iter_mut() {
                let unknown = c
                    .def
                    .map(|d| d.item_class.is_empty() && d.item_name.is_empty())
                    .unwrap_or(true);
                if !unknown {
                    continue;
                }
                if let Some(e) = names.get(c.item.id) {
                    c.name = e.name.clone();
                    if c.kind == rules::Kind::Other {
                        c.kind = match community::kind_from_type(&e.kind) {
                            Some("crate") => rules::Kind::Crate,
                            Some("tool") => rules::Kind::Tool,
                            Some("cosmetic") => rules::Kind::Cosmetic,
                            Some("weapon") => rules::Kind::Weapon,
                            _ => c.kind,
                        };
                    }
                    patched += 1;
                }
            }
            println!("community inventory: named {patched} item(s) missing from the schema");
        }
        Err(e) => eprintln!("community inventory unavailable: {e:#}"),
    }

    // deterministic priority order: class, then slot, then name. Category limits
    // (e.g. one page of crafting stock) therefore pick the first items sensibly.
    let mut order: Vec<usize> = (0..classified.len()).collect();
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

    let bucket_count = ruleset.categories.len() + 1;
    let mut buckets: Vec<Vec<usize>> = vec![Vec::new(); bucket_count];
    for (pos, item_idx) in order.iter().enumerate() {
        buckets[assignment[pos]].push(*item_idx);
    }

    let names = ruleset.all_names();
    println!("categories:");
    for (i, bucket) in buckets.iter().enumerate() {
        println!("  {:>3}  {:<22} {:>4} items", i + 1, names[i], bucket.len());
    }

    if show_unsorted {
        let last = buckets.len() - 1;
        println!("\nunsorted items:");
        let mut labels: Vec<String> = buckets[last]
            .iter()
            .map(|i| {
                let c = &classified[*i];
                format!("{} [{}]", c.name, c.def.map(|d| d.item_class.clone()).unwrap_or_default())
            })
            .collect();
        labels.sort();
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for l in labels {
            *counts.entry(l).or_insert(0) += 1;
        }
        for (label, n) in counts {
            println!("  {n:>3}  {label}");
        }
    }

    // desired layout: categories in layout order, weapons last and kept together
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
            // a 148-item crate pile may split; everything else stays on one page
            keep_together: name != "Crates & Tools",
            trailing_gap: 0,
            separator: None,
        });
    }

    let plan = layout::build(&inputs, session.inv.slots)?;
    let desired: BTreeMap<u32, u64> =
        plan.placements.iter().map(|p| (p.slot, p.item)).collect();

    println!("\nlayout:");
    for span in &plan.spans {
        let pages = if span.start_page == span.end_page {
            format!("page {}", span.start_page)
        } else {
            format!("pages {}-{}", span.start_page, span.end_page)
        };
        println!("  {:<22} {:>4} items   {pages}", span.name, span.count);
    }

    let current = current_slots(&session.inv);
    if plan.slots_used > session.inv.slots {
        bail!(
            "layout needs {} slots but the backpack has {}",
            plan.slots_used,
            session.inv.slots
        );
    }

    let moves = planner::plan(&current, &desired, session.inv.slots)?;
    planner::simulate(&current, &moves, session.inv.slots)?;

    println!(
        "\nplanned {} moves for {} items across {} pages",
        moves.len(),
        desired.len(),
        plan.pages_used
    );

    // preview of the resulting first page
    println!("\nafter sorting, page 1:");
    for row in 0..5 {
        let mut line = String::new();
        for col in 0..10 {
            let pos = row * 10 + col + 1;
            let label = desired
                .get(&pos)
                .and_then(|id| classified.iter().find(|c| c.item.id == *id))
                .map(|c| {
                    let n = c.name.clone();
                    if n.chars().count() > 14 {
                        format!("{}…", n.chars().take(13).collect::<String>())
                    } else {
                        n
                    }
                })
                .unwrap_or_else(|| ".".to_string());
            line.push_str(&format!("{pos:>3} {label:<15}|"));
        }
        println!("{line}");
    }

    if !apply {
        println!("\n(dry run — pass --apply to send these moves)");
        return Ok(());
    }

    // send in batches, then verify against a fresh cache
    let pre = backup::save(std::path::Path::new(BACKUP_DIR), &session.inv)?;
    println!("pre-sort backup: {}", pre.display());

    const BATCH: usize = 50;
    let mut sent = 0;
    for chunk in moves.chunks(BATCH) {
        session.move_many(chunk)?;
        sent += chunk.len();
        println!("sent {sent}/{}", moves.len());
        std::thread::sleep(Duration::from_millis(400));
    }

    session.settle(Duration::from_millis(1500), Duration::from_secs(15));
    session.refresh(Duration::from_secs(30))?;

    let mut ok = 0;
    let mut wrong = Vec::new();
    for (want_slot, item_id) in &desired {
        match session.item(*item_id) {
            Some(item) if item.position == *want_slot => ok += 1,
            Some(item) => wrong.push((*item_id, *want_slot, item.position)),
            None => wrong.push((*item_id, *want_slot, 0)),
        }
    }
    println!("\nverified {ok}/{} items in place", desired.len());
    for (id, want, got) in wrong.iter().take(10) {
        println!("  item {id}: wanted {want}, got {got}");
    }
    if !wrong.is_empty() {
        bail!("{} items did not land", wrong.len());
    }
    Ok(())
}

/// Synthetic plan for `demo`: real defs straight out of the cached schema, so the
/// full UI can be opened and checked with Steam closed.
fn demo_plan() -> Result<pipeline::Plan> {
    use crate::rules::Kind;

    let schema = pipeline::load_cached_schema()?;
    let mut defs: Vec<&schema::ItemDef> = schema
        .items
        .values()
        // war paints have no image_inventory (their icon is a model), but they belong in a
        // realistic demo bag
        .filter(|d| !d.image_inventory.is_empty() || d.paintkit.is_some())
        .collect();
    defs.sort_by_key(|d| d.defindex);

    let mut weapons: Vec<&schema::ItemDef> = Vec::new();
    let mut cosmetics: Vec<&schema::ItemDef> = Vec::new();
    let mut tools: Vec<&schema::ItemDef> = Vec::new();
    let mut crates: Vec<&schema::ItemDef> = Vec::new();
    for d in defs {
        let name = schema.display(d);
        if d.is_weapon() {
            weapons.push(d);
        } else if d.is_cosmetic() {
            cosmetics.push(d);
        } else if d.is_tool() {
            if name.contains("Crate") || name.contains("Case") {
                crates.push(d);
            } else {
                tools.push(d);
            }
        }
    }
    weapons.truncate(160);
    cosmetics.truncate(220);
    tools.truncate(40);
    crates.truncate(24);
    if crates.is_empty() {
        crates = tools.clone();
    }

    /// Unique-heavy, but every quality id 0..=15 appears, so any quality rule has material.
    const QUAL_CYCLE: [u32; 32] = [
        6, 6, 6, 11, 6, 1, 6, 3, 6, 5, 6, 13, 6, 14, 6, 15, 6, 12, 0, 6, 2, 6, 4, 6, 7, 6, 8, 6, 9, 6,
        10, 6,
    ];

    /// 80 pages of 50 - the current in-game backpack cap is 4,000 items.
    const SLOTS: u32 = 4000;

    let mut items: Vec<pipeline::ItemView> = Vec::with_capacity(SLOTS as usize);
    for n in 0..SLOTS {
        // interleaved kinds, so the bag arrives unsorted and the planner has real work
        let (pool, kind) = match n % 16 {
            0..=7 => (&weapons, Kind::Weapon),
            8..=11 => (&cosmetics, Kind::Cosmetic),
            12..=13 => (&crates, Kind::Crate),
            _ => (&tools, Kind::Tool),
        };
        if pool.is_empty() {
            continue;
        }
        let d: &schema::ItemDef = pool[(n as usize * 13 + n as usize / 5) % pool.len()];
        items.push(pipeline::ItemView {
            equipped: Vec::new(),
            is_new: false,
            paintkit: None,
            decal: None,
            pos: items.len() as u32 + 1,
            id: 7_000_000_000 + n as u64,
            defindex: d.defindex,
            name: schema.display(d),
            weapon: String::new(),
            quality: QUAL_CYCLE[n as usize % QUAL_CYCLE.len()],
            level: 1,
            slot: d.slot_label().to_string(),
            class: d.class_label(),
            kind,
            halloween: d.is_halloween_only() || n % 13 == 0,
            // a slice of copies is untradable / uncraftable, so "dupes" rules have
            // ineligible items to deal with instead of an easy all-green set
            craftable: Some(n % 9 != 0),
            paintable: false,
            tradable: Some(n % 7 != 0),
            // give a few demo items charges so the tooltip line can be seen
            uses: if n % 23 == 0 { 5 } else { 0 },
            marketable: Some(n % 11 != 0),
            info: Vec::new(),
            icon: d.image_inventory.clone(),
            icon_url: pipeline::icon_urls()
                .get(&d.defindex)
                .cloned()
                .unwrap_or_default(),
            icon_url_alt: String::new(),
            desc: schema.description(d),
            grade: schema.paint_grade(d.defindex).map(|g| g.to_string()),
            strange_rank: schema.strange_rank(n as u32 * 137 % 12000),
            wear: String::new(),
        });
    }

    let desired: BTreeMap<u32, u64> = items.iter().map(|i| (i.pos, i.id)).collect();

    Ok(pipeline::Plan {
        paint_targets: Vec::new(),
        // placeholder: the demo never talks to Steam
        steam_id: 76561190000000000,
        slots: SLOTS,
        pages: SLOTS / pipeline::SLOTS_PER_PAGE,
        items,
        categories: Vec::new(),
        desired,
        moves: Vec::new(),
        notes: vec!["offline demo layout - 80 pages, all qualities".into()],
    })
}

/// Dump a single definition with its resolved prefab chain.
/// Reads cache/items_game.txt directly, so it works with Steam closed.

/// What a decorated weapon would show for a given paintkit id: the skin name, its grade,
/// the war paint item behind it, and the artwork URL.
fn cmd_skin(paintkit: u32, weapon: Option<u32>, wear: u32) -> anyhow::Result<()> {
    let schema = pipeline::load_cached_schema()?;
    println!("paintkit {paintkit}");
    println!("  name        {:?}", crate::schema::paintkit_name(paintkit));
    println!(
        "  grade       {:?} -> {:?}",
        schema.paint_grade_for_paintkit(paintkit),
        schema
            .paint_grade_for_paintkit(paintkit)
            .and_then(crate::schema::grade_name)
    );
    match schema.warpaint_defindex(paintkit) {
        Some(def) => {
            println!("  warpaint     {def}");
            println!("  artwork      {}", crate::icons::warpaint_url(def));
            if let Some(d) = schema.items.get(&def) {
                println!("  paint name   {}", d.name);
            }
        }
        None => println!("  warpaint     (not in schema)"),
    }
    if let Some(w) = weapon {
        println!(
            "  render       https://scrap.tf/img/items/warpaint/{w}_{paintkit}_{wear}_0.png"
        );
    }
    Ok(())
}

fn cmd_def(defindex: u32) -> Result<()> {
    let schema = pipeline::load_cached_schema()?;
    let def = schema
        .get(defindex)
        .ok_or_else(|| anyhow::anyhow!("defindex {defindex} not in schema"))?;
    println!("defindex      {defindex}");
    println!("key           {}", def.key);
    println!("display       {}", schema.display(def));
    println!("name          {}", def.name);
    println!("item_name     {}", def.item_name);
    println!("item_class    {:?}", def.item_class);
    println!("item_slot     {:?}", def.item_slot);
    if let Some(grade) = schema.paint_grade_name(defindex) {
        println!("paint grade   {grade}");
    }
    println!("craft_class   {:?}", def.craft_class);
    println!("base_item     {:?}", def.base_item_name);
    println!("holiday       {:?}", def.holiday_restriction);
    println!("classes       {:?}", def.used_by_classes);
    println!("capabilities  {:?}", def.capabilities);
    println!("prefabs       {:?}", def.prefabs);
    Ok(())
}

/// Save the current layout to backups/.
fn cmd_backup() -> Result<()> {
    let session = open_session()?;
    let path = backup::save(std::path::Path::new(BACKUP_DIR), &session.inv)?;
    println!(
        "backup written: {} ({} items, {} slots)",
        path.display(),
        session.inv.items.len(),
        session.inv.slots
    );
    Ok(())
}

/// Restore a saved layout (default: newest backup).
fn cmd_undo(source: Option<&str>, apply: bool) -> Result<()> {
    let mut session = open_session()?;
    let dir = std::path::Path::new(BACKUP_DIR);
    let path = match source {
        Some(p) => std::path::PathBuf::from(p),
        None => backup::latest(dir)?,
    };
    let b = backup::load(&path)?;
    let (desired, missing) = b.desired_map(&session.inv);
    println!(
        "restoring {} — {} entries, {} item(s) no longer in the backpack",
        path.display(),
        b.entries.len(),
        missing
    );
    if desired.is_empty() {
        bail!("nothing to restore (all items in that backup are gone)");
    }

    let current = current_slots(&session.inv);
    let moves = planner::plan(&current, &desired, session.inv.slots)?;
    planner::simulate(&current, &moves, session.inv.slots)?;
    println!("planned {} moves", moves.len());

    if !apply {
        println!("(dry run — pass --apply to send these moves)");
        return Ok(());
    }

    let pre = backup::save(dir, &session.inv)?;
    println!("pre-undo backup: {}", pre.display());

    const BATCH: usize = 50;
    for chunk in moves.chunks(BATCH) {
        session.move_many(chunk)?;
        std::thread::sleep(Duration::from_millis(400));
    }
    session.settle(Duration::from_millis(1500), Duration::from_secs(15));
    session.refresh(Duration::from_secs(30))?;

    let mut ok = 0;
    let mut wrong = 0;
    for (slot, id) in &desired {
        match session.item(*id) {
            Some(item) if item.position == *slot => ok += 1,
            _ => wrong += 1,
        }
    }
    println!("restored {ok}/{} items in place", desired.len());
    if wrong > 0 {
        bail!("{wrong} items did not land");
    }
    Ok(())
}

fn cmd_icon(defindex: u32) -> Result<()> {
    let cache = std::path::Path::new("cache/items_game.txt");
    if !cache.exists() {
        bail!("no schema cache yet — run `tf2-sorter classify 1` once");
    }
    let schema = schema::Schema::load_or_download(cache, "http://unused")?;
    let def = schema
        .get(defindex)
        .ok_or_else(|| anyhow::anyhow!("defindex {defindex} not in schema"))?;
    println!("def {defindex}: image_inventory = {:?}", def.image_inventory);
    if def.image_inventory.is_empty() {
        bail!("this def has no image_inventory");
    }

    let tf = icons::tf_dir().ok_or_else(|| anyhow::anyhow!("could not locate the TF2 folder"))?;
    println!("tf dir: {}", tf.display());
    let store = icons::IconStore::new(&tf);
    let (w, h, rgba) = store
        .load(&def.image_inventory)
        .ok_or_else(|| anyhow::anyhow!("icon decode failed (see [icons] log)"))?;

    // crude sanity metrics
    let opaque = rgba.chunks_exact(4).filter(|p| p[3] > 16).count();
    println!("decoded {w}x{h}, {} bytes, {opaque} non-transparent px", rgba.len());

    std::fs::create_dir_all("cache").ok();
    let path = format!("cache/icon_{defindex}.png");
    let img = image::RgbaImage::from_raw(w, h, rgba)
        .ok_or_else(|| anyhow::anyhow!("buffer size mismatch"))?;
    img.save(&path)?;
    println!("wrote {path}");
    Ok(())
}

/// Hide the console window the GUI build would otherwise drag around.
///
/// The binary is a console-subsystem exe so the CLI keeps working (stdout is inherited).
/// That means double-clicking it also opens a second window, and *closing that window
/// terminates the process* - which is exactly what happened to a user mid-inventory.
/// Hiding it at startup leaves the handles intact (CLI output still works when the app is
/// started from a terminal) but removes the trap.
#[cfg(windows)]
fn hide_console_window_if_gui() {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetConsoleWindow() -> isize;
    }
    #[link(name = "user32")]
    extern "system" {
        fn ShowWindow(hwnd: isize, cmd: i32) -> i32;
    }
    const SW_HIDE: i32 = 0;
    unsafe {
        let hwnd = GetConsoleWindow();
        if hwnd != 0 {
            ShowWindow(hwnd, SW_HIDE);
        }
    }
}

#[cfg(not(windows))]
fn hide_console_window_if_gui() {}

/// Shared path for CLI item actions: describe, dry-run by default, then send and verify.
fn cmd_run_action(action: actions::Action, apply: bool) -> Result<()> {
    let mut session = open_session()?;
    let plan = pipeline::build(&mut session)?;
    let names = actions::name_map(&plan);
    println!("action: {}", action.describe(&names));
    println!("warning: {}", action.consequence());
    let (msg_type, packet) = wire::encode_action(&action)?;
    println!(
        "packet: msg 0x{msg_type:08X}, {} bytes: {}",
        packet.len(),
        hex::encode(&packet[..packet.len().min(64)])
    );
    if !apply {
        println!("(dry run — pass --apply to send it to the GC)");
        return Ok(());
    }
    let report = actions::execute(&mut session, &action, &plan)?;
    println!("{}", report.format());
    println!("verification: {}", report.evidence());
    if !report.ok {
        bail!("the GC did not confirm the action");
    }
    Ok(())
}

/// Diagnostic: list items the GC reports as unplaced (position 0). The backpack
/// grid used to drop these entirely, which made new items look absent.
/// Same automatic placement the GUI performs on startup, exposed for verification.
fn cmd_place_new() -> Result<()> {
    let mut session = open_session()?;
    let moves = Session::placement_moves(&session.inv);
    println!("{} new item(s) awaiting placement", moves.len());
    if moves.is_empty() {
        return Ok(());
    }
    let backup = backup::save(std::path::Path::new(BACKUP_DIR), &session.inv)?;
    println!("backup: {}", backup.display());
    match Session::auto_place_new(&mut session)? {
        Some(text) => println!("{text}"),
        None => println!("nothing to place"),
    }
    Ok(())
}

fn cmd_unplaced() -> Result<()> {
    let mut session = open_session()?;
    let plan = pipeline::build(&mut session)?;
    for note in &plan.notes {
        println!("note: {note}");
    }
    let schema = load_schema(&session)?;
    let attrs = rules::AttrIds::from_schema(&schema);
    let community = if std::env::var_os("TF2SORTER_NO_COMMUNITY").is_none() {
        community::Names::fetch(session.inv.steam_id).ok()
    } else {
        None
    };
    for item in session.inv.items.iter().filter(|i| i.position == 0) {
        let classified = rules::classify(item, &schema, &attrs);
        let image = classified
            .def
            .map(|d| d.image_inventory.as_str())
            .unwrap_or("");
        let cdn = community
            .as_ref()
            .and_then(|names| names.get(item.id))
            .map(|e| e.icon_url.as_str())
            .unwrap_or("");
        let schema_cdn = crate::pipeline::icon_urls()
            .get(&item.def_index)
            .map(String::as_str)
            .unwrap_or("");
        let view = plan.items.iter().find(|i| i.id == item.id);
        println!(
            "id={} def={} name={:?} in_plan={} view_icon={:?} community_icon={} schema_icon={} image={:?}",
            item.id,
            item.def_index,
            classified.name,
            view.is_some(),
            view.map(|v| v.icon_url.as_str()).unwrap_or(""),
            if cdn.is_empty() { "<none>" } else { "<found>" },
            if schema_cdn.is_empty() { "<none>" } else { "<found>" },
            image
        );
    }
    Ok(())
}

fn cmd_usable() -> Result<()> {
    let mut session = open_session()?;
    let plan = pipeline::build(&mut session)?;
    for item in actions::usable_items(&plan) {
        let hints: Vec<&str> = item.suggestions.iter().map(|s| s.label()).collect();
        println!(
            "{}  id={} def={}  [{}]",
            item.name,
            item.id,
            item.defindex,
            hints.join(", ")
        );
    }
    Ok(())
}

fn main() {
    // Every runtime path (cache/, backups/, settings, planned layout) is relative to
    // the executable. Make that true even for shortcuts with a different "Start in"
    // and for CLI commands launched from another directory.
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let _ = std::env::set_current_dir(dir);
        }
    }
    // only when the window is what was asked for - `status`, `backup`, ... keep their console
    let wants_gui = std::env::args().nth(1).map(|a| a == "gui").unwrap_or(true);
    if wants_gui {
        hide_console_window_if_gui();
    }
    if let Err(err) = run() {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();

    // No arguments (or "gui") launches the window; everything else is the CLI.
    if args.is_empty() || args[0] == "gui" {
        // single instance: two clients fighting over the same GC session is the
        // main cause of "timed out waiting for GC message"
        let _guard = std::net::TcpListener::bind("127.0.0.1:45990")
            .map_err(|_| anyhow::anyhow!("TF2 Sorter is already running"))?;
        ui::run().map_err(|e| anyhow::anyhow!("gui failed: {e}"))?;
        return Ok(());
    }

    let cmd = args.first().map(String::as_str).unwrap_or("status");
    match cmd {
        "gui" => {
            ui::run().map_err(|e| anyhow::anyhow!("gui failed: {e}"))?;
            Ok(())
        }
        "status" => cmd_status(),
        "dump" => cmd_dump(args.get(1).and_then(|s| s.parse().ok()).unwrap_or(1)),
        "move" => {
            let id: u64 = args.get(1).and_then(|s| s.parse().ok()).ok_or_else(|| {
                anyhow::anyhow!("usage: tf2-sorter move <item_id> <position>")
            })?;
            let pos: u32 = args.get(2).and_then(|s| s.parse().ok()).ok_or_else(|| {
                anyhow::anyhow!("usage: tf2-sorter move <item_id> <position>")
            })?;
            cmd_move(id, pos)
        }
        "swap" => {
            let a: u64 = args.get(1).and_then(|s| s.parse().ok()).ok_or_else(|| {
                anyhow::anyhow!("usage: tf2-sorter swap <item_a> <item_b>")
            })?;
            let b: u64 = args.get(2).and_then(|s| s.parse().ok()).ok_or_else(|| {
                anyhow::anyhow!("usage: tf2-sorter swap <item_a> <item_b>")
            })?;
            cmd_swap(a, b)
        }
        "plan-demo" => cmd_plan_demo(),
        "demo" => {
            ui::run_demo(demo_plan()?).map_err(|e| anyhow::anyhow!("gui failed: {e}"))?;
            Ok(())
        }
        "classify" => cmd_classify(args.get(1).and_then(|s| s.parse().ok()).unwrap_or(20)),
        "sort" => cmd_sort(args.iter().any(|a| a == "--apply"), args.iter().any(|a| a == "--show")),
        "gcsort" => {
            let sort_type: u32 = args
                .get(1)
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| anyhow::anyhow!("usage: tf2-sorter gcsort <type>"))?;
            let mut session = open_session()?;
            println!("sending k_EMsgGCSortItems with sort_type {sort_type}");
            session.sort_backpack(sort_type)?;
            session.settle(Duration::from_millis(1500), Duration::from_secs(10));
            session.refresh(Duration::from_secs(20))?;
            print_status(&session);
            Ok(())
        }
        "def" => {
            let idx: u32 = args
                .get(1)
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| anyhow::anyhow!("usage: tf2-sorter def <defindex>"))?;
            cmd_def(idx)
        }
        "names" => {
            let schema = pipeline::load_cached_schema()?;
            let mut defs: Vec<(&u32, &schema::ItemDef)> = schema.items.iter().collect();
            defs.sort_by_key(|(d, _)| **d);
            for (d, def) in defs {
                println!("{d}	{}", schema.display(def));
            }
            Ok(())
        }
        "skin" => {
            let pk: u32 = args
                .get(1)
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| anyhow::anyhow!("usage: tf2-sorter skin <paintkit id> [weapon defindex] [wear]"))?;
            let weapon: Option<u32> = args.get(2).and_then(|s| s.parse().ok());
            let wear: u32 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(1);
            cmd_skin(pk, weapon, wear)
        }
        "vpkfind" => {
            let needle = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("usage: tf2-sorter vpkfind <substring>"))?
                .to_lowercase();
            let tf = icons::tf_dir().ok_or_else(|| anyhow::anyhow!("TF2 folder not found"))?;
            let vpk = vpk::Vpk::open(&tf.join("tf2_textures_dir.vpk"))?;
            let mut n = 0;
            for entry in vpk.entries() {
                if entry.contains(&needle) {
                    println!("{entry}");
                    n += 1;
                    if n > 60 {
                        println!("…");
                        break;
                    }
                }
            }
            println!("{n} match(es) for {needle:?}");
            Ok(())
        }
        "vpkget" => {
            let path = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("usage: tf2-sorter vpkget <entry> [out]"))?;
            let tf = icons::tf_dir().ok_or_else(|| anyhow::anyhow!("TF2 folder not found"))?;
            let vpk = vpk::Vpk::open(&tf.join("tf2_misc_dir.vpk"))?;
            let data = vpk.read(path)?;
            let out = args.get(2).cloned().unwrap_or_else(|| "vpk_entry.bin".into());
            std::fs::write(&out, &data)?;
            println!("{} bytes -> {out}", data.len());
            Ok(())
        }
        "backup" => cmd_backup(),
        "icon" => {
            let idx: u32 = args
                .get(1)
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| anyhow::anyhow!("usage: tf2-sorter icon <defindex>"))?;
            cmd_icon(idx)
        }
        "undo" => {
            let apply = args.iter().any(|a| a == "--apply");
            let source = args
                .iter()
                .skip(1)
                .find(|a| !a.starts_with("--"))
                .map(String::as_str);
            cmd_undo(source, apply)
        }
        "usable" => cmd_usable(),
        "unplaced" => cmd_unplaced(),
        "place-new" => cmd_place_new(),
        "use" | "expand" | "stocking" => {
            let id: u64 = args
                .get(1)
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| anyhow::anyhow!("usage: tf2-sorter use <item_id> [--apply]"))?;
            cmd_run_action(
                actions::Action::UseItem { item: id },
                args.iter().any(|a| a == "--apply"),
            )
        }
        "unbox" | "open" => {
            let key: u64 = args
                .get(1)
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| anyhow::anyhow!("usage: tf2-sorter unbox <key_id|0> <case_id> [--apply]"))?;
            let item: u64 = args
                .get(2)
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| anyhow::anyhow!("usage: tf2-sorter unbox <key_id|0> <case_id> [--apply]"))?;
            cmd_run_action(
                actions::Action::UnlockCrate { key, item },
                args.iter().any(|a| a == "--apply"),
            )
        }
        "act" => {
            let json = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("usage: tf2-sorter act '<Action JSON>' [--apply]"))?;
            cmd_run_action(
                serde_json::from_str(json)?,
                args.iter().any(|a| a == "--apply"),
            )
        }
        other => bail!("unknown command {other:?} (status|dump|move|swap|plan-demo|classify|sort|gcsort|def|backup|undo|usable|use|unbox|act)"),
    }
}

#[cfg(test)]
mod demo_tests {
    use super::demo_plan;

    /// The offline demo is the fixture every page rule gets tested against, so it has to
    /// keep 40 full pages and at least one item of every quality id the game can produce.
    #[test]
    fn demo_covers_every_quality_across_80_pages() {
        let plan = demo_plan().expect("demo plan builds");
        assert_eq!(plan.slots, 4000);
        assert_eq!(plan.pages, 80);
        assert_eq!(plan.items.len(), 4000);

        let seen: std::collections::BTreeSet<u32> = plan.items.iter().map(|i| i.quality).collect();
        for q in 0u32..=15 {
            assert!(seen.contains(&q), "quality {q} has no demo item");
        }

        // dupes and ineligible copies have to exist, or the dedupe rules can't be exercised
        assert!(plan.items.iter().any(|i| i.craftable == Some(false)), "no uncraftable demo item");
        assert!(plan.items.iter().any(|i| i.tradable == Some(false)), "no untradable demo item");
        assert!(plan.items.iter().any(|i| i.halloween), "no holiday demo item");
        assert!(plan.items.iter().any(|i| i.kind == crate::rules::Kind::Crate), "no crate demo item");
    }

    /// The demo bag must make every quality selectable in the filter menu (the bug was an
    /// empty menu because the demo assigned `plan` without deriving the list).
    #[test]
    fn demo_makes_every_quality_filterable() {
        let plan = demo_plan().expect("demo plan builds");
        let present = crate::ui::distinct_qualities(&plan.items);
        assert_eq!(present, (0u32..=15).collect::<Vec<_>>(), "bag should hold every quality");
        let options = crate::ui::QualityFilter::options(&present);
        assert_eq!(options.len(), 17, "any + 16");
        let labels: Vec<&str> = options.iter().map(|f| f.label()).collect();
        for want in ["ANY QUALITY", "UNIQUE", "STRANGE", "HAUNTED", "COLLECTOR'S", "DECORATED"] {
            assert!(labels.contains(&want), "missing {want} in {labels:?}");
        }
    }

}
