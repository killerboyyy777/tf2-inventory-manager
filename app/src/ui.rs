//! Two-inventory editor: the live backpack on the left, an editable plan on the
//! right. Nothing reaches Steam until Apply.
//!
//! Colours/metrics come from the game's own resources (see PHASE1-RESEARCH.md):
//! panel #2E2B2A, quality colours from clientscheme.res.

use crate::actions as act;
use crate::editor::{Editor, SortKey};
use crate::icons::{IconRequest, IconStore, Requested};
use crate::pipeline::{self, ItemView, Plan};
use crate::rules::Kind;
use eframe::egui;
use std::collections::{BTreeMap, HashMap};
use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
use std::sync::Arc;

pub enum Command {
    Reload,
    Apply(BTreeMap<u32, u64>),
    /// A GC item action. Runs on the worker thread, which owns the session.
    DoAction(crate::actions::Action),
    /// Convert craftable weapons into as much Refined Metal as possible.
    AutoCraft,
}

pub struct UiMsg {
    pub plan: Option<Plan>,
    pub log: Option<String>,
    pub error: Option<String>,
    /// Result of a GC item action, including the fresh-cache verification.
    pub action_report: Option<crate::actions::ActionReport>,
    /// True when this plan follows a GC item action; the editor must be rebuilt from it
    /// and must not replay the saved layout onto a bag whose items may be gone.
    pub actioned: bool,
    /// Worker-side sequence number. A UI busy flag is cleared only by a reply carrying
    /// the sequence of the command that set it.
    pub epoch: u64,
    /// true when the user asked for a Reload: the editor is rebuilt from the fresh plan
    reloaded: bool,
    /// true when this plan is the result of an Apply — the editor must be rebuilt
    /// from it even if it still looked dirty, otherwise the "Apply N changes"
    /// button never goes away and the confirm dialog loops.
    pub applied: bool,
}

const PANEL_BG: (u8, u8, u8) = (46, 43, 42);
const SLOT_BG: (u8, u8, u8) = (26, 24, 23);
const SLOT_EMPTY: (u8, u8, u8) = (38, 35, 34);
const COLS: u32 = 10;
const ROWS: u32 = 5;
// Slots are TF2's own size: backpackpanel.res sets item_backpack_offcenter_x -288
// (grid 576 wide), xdelta 4, ydelta 3. 10 columns => (576 - 9*4)/10 = 54 px slots.
const GAP: f32 = 4.0;
const ROW_GAP: f32 = 3.0;
const PER_PAGE: u32 = COLS * ROWS;

/// TF2 quality colours, taken verbatim from the game's `resource/clientscheme.res`
/// (`QualityColorNormal` .. `QualityColorPaintkitWeapon`). Ids are `tf2_enum::Quality`,
/// so 6 = Unique (gold), 13 = Haunted, 15 = Decorated Weapon.

/// Border / name colour for an item: war paints follow their **grade**, everything else
/// follows its quality. A Commando paint is Unique in the schema but must read purple.

/// Where an item's picture comes from - split out from `icon_key` so the precedence is
/// testable without a VPK index.
pub enum IconPick {
    Vpk(String),
    Url(String, Option<String>),
}

/// Precedence: war paint pattern > VPK texture > community icon > VPK fallback.
///
/// War paints come first because their def has no `image_inventory` and the `icon_url`
/// Valve supplies for them is the generic blank canvas, not the paint's own artwork.
pub fn pick_icon(it: &crate::pipeline::ItemView, vpk_ok: bool) -> Option<(u64, IconPick)> {
    if it.name.to_uppercase().ends_with("WAR PAINT") {
        return Some((
            it.defindex as u64,
            IconPick::Url(crate::icons::warpaint_url(it.defindex), None),
        ));
    }
    if vpk_ok {
        return Some((it.defindex as u64, IconPick::Vpk(it.icon.clone())));
    }
    if !it.icon_url.is_empty() {
        let alt = if it.icon_url_alt.is_empty() {
            None
        } else {
            Some(it.icon_url_alt.clone())
        };
        return Some((
            // the alt matters: a painted render that 404s falls back to the skin artwork
            crate::icons::url_key(&it.icon_url),
            IconPick::Url(it.icon_url.clone(), alt),
        ));
    }
    if !it.icon.is_empty() {
        return Some((it.defindex as u64, IconPick::Vpk(it.icon.clone())));
    }
    None
}

fn item_color(it: &crate::pipeline::ItemView) -> egui::Color32 {
    if let Some(grade) = &it.grade {
        if let Some((r, g, b)) = crate::schema::grade_colour(grade) {
            return egui::Color32::from_rgb(r, g, b);
        }
    }
    quality_color(it.quality)
}

fn quality_color(q: u32) -> egui::Color32 {
    let (r, g, b) = match q {
        0 => (178, 178, 178),  // Normal            QualityColorNormal
        1 => (77, 116, 85),    // Genuine           QualityColorrarity1
        2 => (141, 131, 75),   // rarity2           QualityColorrarity2
        3 => (71, 98, 145),    // Vintage           QualityColorVintage
        4 => (204, 204, 250),  // rarity3           QualityColorrarity3
        5 => (134, 80, 172),   // Unusual           QualityColorrarity4
        6 => (255, 215, 0),    // Unique            QualityColorUnique (gold)
        7 => (112, 176, 74),   // Community         QualityColorCommunity
        8 => (165, 15, 121),   // Valve             no scheme entry; developer magenta
        9 => (112, 176, 74),   // Self-Made         QualityColorSelfMade
        10 => (71, 98, 145),   // Customized        QualityColorCustomized
        11 => (207, 106, 50),  // Strange           QualityColorStrange
        12 => (134, 80, 172),  // Completed         QualityColorCompleted
        13 => (56, 243, 171),  // Haunted           QualityColorHaunted
        14 => (170, 0, 0),     // Collector's       QualityColorCollectors
        15 => (250, 250, 250), // Decorated Weapon  QualityColorPaintkitWeapon
        _ => (178, 178, 178),
    };
    egui::Color32::from_rgb(r, g, b)
}

/// Offline UI preview: same window and painting, driven by a synthetic plan, so
/// the grid can be checked without Steam or the GC.
pub fn run_demo(plan: Plan) -> eframe::Result<()> {
    let (_msg_tx, msg_rx) = channel::<UiMsg>();
    // no worker in demo mode: drop the receiving end so `send` fails immediately
    let (cmd_tx, cmd_rx) = channel::<Command>();
    drop(cmd_rx);
    let store = Arc::new(IconStore::new(&crate::icons::tf_dir().unwrap_or_default()));
    store.prune(400 * 1024 * 1024); // 400 MB of cached icons is plenty
    let (req_tx, req_rx) = channel::<IconRequest>();
    let (icon_tx, icon_rx) = channel::<(u64, u32, u32, Vec<u8>)>();
    crate::icons::spawn_worker(store.clone(), req_rx, icon_tx);

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1500.0, 900.0])
            .with_title("TF2 Inventory Manager (demo)")
            .with_icon(app_icon()),
        ..Default::default()
    };
    eframe::run_native(
        &format!("TF2 Inventory Manager v{}", env!("CARGO_PKG_VERSION")),
        options,
        Box::new(move |cc| {
            let mut app = App::new(msg_rx, cmd_tx, req_tx, icon_rx, store.clone());
            app.apply_theme(&cc.egui_ctx);
            app.editor = Some(Editor::from_plan(&plan));
            // dev hook: TF_SORTER_DEMO_FILTER=scrap starts the demo with a search typed in,
            // so the clear cross can be seen (and measured) in screenshots
            if let Some(text) = std::env::var_os("TF_SORTER_DEMO_FILTER") {
                app.filters.text = text.to_string_lossy().into_owned();
            }
            app.set_plan(plan.clone());
            app.log = "demo layout — no GC session".into();
            Ok(Box::new(app))
        }),
    )
}

pub fn run() -> eframe::Result<()> {
    let (msg_tx, msg_rx) = channel::<UiMsg>();
    let (cmd_tx, cmd_rx) = channel::<Command>();
    std::thread::spawn(move || worker(msg_tx, cmd_rx));

    let store = Arc::new(IconStore::new(&crate::icons::tf_dir().unwrap_or_default()));
    store.prune(400 * 1024 * 1024); // 400 MB of cached icons is plenty
    let (req_tx, req_rx) = channel::<IconRequest>();
    let (icon_tx, icon_rx) = channel::<(u64, u32, u32, Vec<u8>)>();
    crate::icons::spawn_worker(store.clone(), req_rx, icon_tx);

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1500.0, 900.0])
            .with_title(format!("TF2 Inventory Manager v{}", env!("CARGO_PKG_VERSION")))
            .with_icon(app_icon()),
        ..Default::default()
    };
    eframe::run_native(
        "TF2 Inventory Manager",
        options,
        Box::new(move |cc| {
            let mut app = App::new(msg_rx, cmd_tx, req_tx, icon_rx, store.clone());
            app.apply_theme(&cc.egui_ctx);
            Ok(Box::new(app))
        }),
    )
}

fn worker(tx: Sender<UiMsg>, rx: Receiver<Command>) {
    let mut session = loop {
        match crate::session::Session::open(&crate::dll_path()) {
            Ok(s) => break s,
            Err(e) => {
                let _ = tx.send(UiMsg {
                    plan: None,
                    log: Some(format!(
                        "waiting for the GC... ({e:#}). Steam must be running and TF2 closed."
                    )),
                    error: None,
                    reloaded: false,
                    applied: false,
                    action_report: None,
                    actioned: false,
                    epoch: 0,
                });
                std::thread::sleep(std::time::Duration::from_secs(10));
            }
        }
    };

    let mut pending_log: Option<String> = None;
    // User preference: new items are placed automatically instead of waiting for an
    // explicit acknowledgement. The game client does not do this, but the app does.
    if std::env::var_os("TF2SORTER_NO_AUTO_PLACE").is_none() {
        if let Ok(path) = crate::backup::save(std::path::Path::new("backups"), &session.inv) {
            eprintln!("[auto-place] backup: {}", path.display());
        }
        match crate::session::Session::auto_place_new(&mut session) {
            Ok(Some(text)) => pending_log = Some(text),
            Ok(None) => {}
            Err(e) => pending_log = Some(format!("auto-place failed: {e:#}")),
        }
    }
    let mut applied = false;
    let mut epoch: u64 = 0;
    // Reload/action handlers already send their own fresh plan. Without this flag the
    // next loop iteration sends a second one that overwrites the action result line.
    let mut skip_next_plan = false;
    loop {
        let built = pipeline::build(&mut session);
        match built {
            Ok(plan) => {
                if skip_next_plan {
                    skip_next_plan = false;
                } else {
                    let _ = tx.send(UiMsg {
                        plan: Some(plan.clone()),
                        log: pending_log.take(),
                        error: None,
                        reloaded: false,
                        applied,
                        action_report: None,
                        actioned: false,
                        epoch,
                    });
                }
                applied = false;
                let command = match rx.recv() {
                    Ok(command) => command,
                    Err(_) => return,
                };
                epoch += 1;
                match command {
                    Command::Apply(desired) => {
                        let current: BTreeMap<u32, u64> = plan
                            .items
                            .iter()
                            .filter(|i| i.pos > 0)
                            .map(|i| (i.pos, i.id))
                            .collect();
                        let result = crate::planner::plan(&current, &desired, plan.slots)
                            .and_then(|moves| {
                                let mut p = plan.clone();
                                p.moves = moves;
                                p.desired = desired.clone();
                                pipeline::apply(&mut session, &p)
                            });
                        pending_log = Some(match result {
                            Ok(s) => s,
                            Err(e) => format!("apply failed: {e:#}"),
                        });
                        applied = true;
                    }
                    Command::Reload => {
                        match pipeline::build(&mut session) {
                            Ok(fresh) => {
                                let mut fresh = fresh;
                                let mut log = format!("reloaded {} item(s)", fresh.items.len());
                                // A retry on Reload is useful when the first auto-place
                                // was rejected by a busy GC.
                                if std::env::var_os("TF2SORTER_NO_AUTO_PLACE").is_none() {
                                    let _ = crate::backup::save(
                                        std::path::Path::new("backups"),
                                        &session.inv,
                                    );
                                    match crate::session::Session::auto_place_new(&mut session) {
                                        Ok(Some(text)) => {
                                            log.push('\n');
                                            log.push_str(&text);
                                            if let Ok(updated) = pipeline::build(&mut session) {
                                                fresh = updated;
                                            }
                                        }
                                        Err(e) => {
                                            log.push('\n');
                                            log.push_str(&format!("auto-place failed: {e:#}"));
                                        }
                                        Ok(None) => {}
                                    }
                                }
                                let _ = tx.send(UiMsg {
                                    plan: Some(fresh),
                                    log: Some(log),
                                    error: None,
                                    reloaded: true,
                                    applied: false,
                                    action_report: None,
                                    actioned: false,
                                    epoch,
                                });
                            }
                            Err(e) => {
                                let _ = tx.send(UiMsg {
                                    plan: None,
                                    log: None,
                                    error: Some(format!("reload failed: {e:#}")),
                                    reloaded: false,
                                    applied: false,
                                    action_report: None,
                                    actioned: false,
                                    epoch,
                                });
                            }
                        }
                        skip_next_plan = true;
                    }
                    Command::DoAction(action) => {
                        // The session is owned by this worker: sending from the UI thread
                        // would mean two clients on one GC pipe. Verify against a fresh
                        // cache before telling the user anything succeeded.
                        let result = crate::actions::execute(&mut session, &action, &plan);
                        match result {
                            Ok(report) => {
                                let text = report.format();
                                let fresh = pipeline::build(&mut session);
                                let error = fresh.as_ref().err().map(|e| format!("refresh failed: {e:#}"));
                                let _ = tx.send(UiMsg {
                                    plan: fresh.ok(),
                                    log: Some(text),
                                    error,
                                    reloaded: false,
                                    applied: false,
                                    action_report: Some(report),
                                    actioned: true,
                                    epoch,
                                });
                            }
                            Err(e) => {
                                let _ = tx.send(UiMsg {
                                    plan: None,
                                    log: None,
                                    error: Some(format!("action failed: {e:#}")),
                                    reloaded: false,
                                    applied: false,
                                    action_report: None,
                                    actioned: true,
                                    epoch,
                                });
                            }
                        }
                        skip_next_plan = true;
                    }
                    Command::AutoCraft => {
                        // Crafting consumes items and produces new IDs, so each tier is
                        // refreshed before the next one. The final diff is the evidence.
                        let before = session.inv.clone();
                        let names = act::name_map(&plan);
                        match crate::crafting::execute_auto_refined(&mut session, &plan) {
                            Ok((log, crafted)) => {
                                let after = session.inv.clone();
                                let report = crate::crafting::report(
                                    "AUTO CRAFT METAL",
                                    &log,
                                    &before,
                                    &after,
                                    &names,
                                );
                                let text = format!("{crafted} craft(s) sent\n{log}");
                                let fresh = pipeline::build(&mut session);
                                let error = fresh.as_ref().err().map(|e| format!("refresh failed: {e:#}"));
                                let _ = tx.send(UiMsg {
                                    plan: fresh.ok(),
                                    log: Some(text),
                                    error,
                                    reloaded: false,
                                    applied: false,
                                    action_report: Some(report),
                                    actioned: true,
                                    epoch,
                                });
                            }
                            Err(e) => {
                                let _ = tx.send(UiMsg {
                                    plan: None,
                                    log: None,
                                    error: Some(format!("auto-craft failed: {e:#}")),
                                    reloaded: false,
                                    applied: false,
                                    action_report: None,
                                    actioned: true,
                                    epoch,
                                });
                            }
                        }
                        skip_next_plan = true;
                    }
                }
            }
            Err(e) => {
                let _ = tx.send(UiMsg {
                    plan: None,
                    log: pending_log.take(),
                    error: Some(format!("{e:#}")),
                    reloaded: false,
                    applied: false,
                    action_report: None,
                    actioned: false,
                    epoch,
                });
                if rx.recv().is_err() {
                    return;
                }
                epoch += 1;
            }
        }
    }
}

// ------------------------------------------------------------------ filters

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Current,
    Planned,
}

/// A paint can or war paint is armed by its right-click menu; the next item click is
/// the target, mirroring the in-game "put this on that item" interaction.
#[derive(Clone, Copy)]
enum PendingTool {
    Paint(u64),
    /// Nametag or description tag item ID, plus whether it is a description tag.
    Name(u64, bool),
}

/// Which action the custom form will build. Kept separate from `Action` so the form
/// can hold half-filled fields without ever producing a packet.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ActionKind {
    Use,
    Unbox,
    Craft,
    TradeUp,
    Delete,
    Wrap,
    Deliver,
    Unwrap,
    Name,
    Describe,
    RemoveName,
    Paint,
    RemoveAttribute,
    Style,
    StrangePart,
    RemoveStrangePart,
    ResetStrangeScores,
    TransferStrangeCount,
    Xifier,
    UpgradeCard,
    RemoveUpgradeCard,
    Autograph,
    WarPaint,
    Sort,
    Raw,
}

impl ActionKind {
    const ALL: &'static [Self] = &[
        Self::Use,
        Self::Unbox,
        Self::Craft,
        Self::TradeUp,
        Self::Delete,
        Self::Wrap,
        Self::Deliver,
        Self::Unwrap,
        Self::Name,
        Self::Describe,
        Self::RemoveName,
        Self::Paint,
        Self::RemoveAttribute,
        Self::Style,
        Self::StrangePart,
        Self::RemoveStrangePart,
        Self::ResetStrangeScores,
        Self::TransferStrangeCount,
        Self::Xifier,
        Self::UpgradeCard,
        Self::RemoveUpgradeCard,
        Self::Autograph,
        Self::WarPaint,
        Self::Sort,
        Self::Raw,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Use => "USE ITEM (stocking / expander)",
            Self::Unbox => "UNBOX CASE (key + case)",
            Self::Craft => "CRAFT (recipe + items)",
            Self::TradeUp => "TRADE-UP (10 items)",
            Self::Delete => "DELETE ITEM",
            Self::Wrap => "GIFT WRAP (wrap + item)",
            Self::Deliver => "DELIVER GIFT (gift + Steam ID)",
            Self::Unwrap => "UNWRAP GIFT",
            Self::Name => "NAME ITEM (nametag + name)",
            Self::Describe => "DESCRIBE ITEM (description tag + text)",
            Self::RemoveName => "REMOVE ITEM NAME",
            Self::Paint => "PAINT ITEM (paint can + item)",
            Self::RemoveAttribute => "REMOVE ATTRIBUTE",
            Self::Style => "SET STYLE",
            Self::StrangePart => "APPLY STRANGE PART",
            Self::RemoveStrangePart => "REMOVE STRANGE PART (score type in EXTRA)",
            Self::ResetStrangeScores => "RESET STRANGE SCORES",
            Self::TransferStrangeCount => "TRANSFER STRANGE COUNT (tool + src + dst)",
            Self::Xifier => "APPLY STRANGIFIER / UNUSUALIFIER",
            Self::UpgradeCard => "APPLY KILLSTREAK UPGRADE CARD",
            Self::RemoveUpgradeCard => "REMOVE UPGRADE CARD (index in EXTRA)",
            Self::Autograph => "APPLY AUTOGRAPH",
            Self::WarPaint => "APPLY WAR PAINT (defindex in EXTRA)",
            Self::Sort => "SORT BACKPACK",
            Self::Raw => "RAW GC PACKET (expert)",
        }
    }
}

/// A quality filter. `None` means "any quality"; anything else is a specific quality id.
///
/// The dropdown is built from the qualities actually present in the loaded backpack
/// (`App::qualities`), so a bag with Collector's or Decorated items can filter for them
/// instead of being limited to a hardcoded shortlist.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct QualityFilter {
    pub id: Option<u32>,
}

impl QualityFilter {
    fn any() -> Self {
        Self { id: None }
    }

    fn test(self, q: u32) -> bool {
        self.id.map_or(true, |want| q == want)
    }

    fn is_any(self) -> bool {
        self.id.is_none()
    }

    /// Filter rows for the dropdown: "any" first, then every quality the bag contains.
    pub fn options(present: &[u32]) -> Vec<QualityFilter> {
        let mut out = vec![QualityFilter::any()];
        out.extend(present.iter().map(|q| QualityFilter { id: Some(*q) }));
        out
    }

    pub fn label(self) -> &'static str {
        match self.id {
            None => "ANY QUALITY",
            Some(q) => quality_label(q),
        }
    }
}

/// Padding inside the filter's search field, and how far the clear cross sits from the
/// field's right edge (Google keeps it around eight points in).
const FIELD_INSET_LEFT: i8 = 5;
const FIELD_INSET_RIGHT: i8 = 14;
const CROSS_INSET: f32 = 8.0;

/// Quality names by id, in `tf2_enum::Quality` order.
pub fn quality_label(id: u32) -> &'static str {
    match id {
        0 => "NORMAL",
        1 => "GENUINE",
        2 => "UNUSED 2",   // schema key `rarity2` - no item carries it
        3 => "VINTAGE",
        4 => "UNUSED 3",   // schema key `rarity3` - no item carries it
        5 => "UNUSUAL",
        6 => "UNIQUE",
        7 => "COMMUNITY",
        8 => "VALVE",
        9 => "SELF-MADE",
        10 => "CUSTOMIZED",
        11 => "STRANGE",
        12 => "COMPLETED",
        13 => "HAUNTED",
        14 => "COLLECTOR'S",
        15 => "DECORATED",
        _ => "OTHER",
    }
}

#[derive(Clone)]
struct Filters {
    text: String,
    quality: QualityFilter,
    kind: usize,
    class: usize,
    craftable_only: bool,
    tradable_only: bool,
    halloween_only: bool,
    /// show only one copy of each unique weapon (the game's "hide duplicates" idea)
    hide_dupes: bool,
    /// show only items that are not in the plan yet (empty-plan mode)
    missing_only: bool,
    /// ids still missing from the plan, filled in by App before drawing
    unplaced_items: std::collections::BTreeSet<u64>,
    /// ids hidden by `hide_dupes` - filled in by App before drawing
    hidden_dupes: std::collections::HashSet<u64>,
    /// draw the item's quality colour as a frame (TF2 cl_showbackpackrarities)
    /// `cl_showbackpackrarities`: 0 = off (default), 1 = quality, 2 = marketable only.
    rarity: u8,
}

impl Filters {
    /// True when the CURRENT bag is being searched/filtered, which switches it to the
    /// gathered "all matches on page 1" view.
    /// Everything that changes what the CURRENT bag shows. A change means "go back to
    /// page 1", the way a creative inventory jumps to the first page of results.
    fn signature(&self) -> String {
        format!(
            "{}|{:?}|{}|{}|{}|{}|{}|{}|{}",
            self.text.trim().to_lowercase(),
            self.quality.id,
            self.kind,
            self.class,
            self.craftable_only,
            self.tradable_only,
            self.halloween_only,
            self.hide_dupes,
            self.missing_only
        )
    }

    fn is_active(&self) -> bool {
        !self.text.trim().is_empty()
            || !self.quality.is_any()
            || self.kind != 0
            || self.class != 0
            || self.craftable_only
            || self.tradable_only
            || self.halloween_only
            || self.hide_dupes
            || self.missing_only
    }
}

impl Default for Filters {
    fn default() -> Self {
        Filters {
            text: String::new(),
            quality: QualityFilter::any(),
            kind: 0,
            class: 0,
            craftable_only: false,
            tradable_only: false,
            halloween_only: false,
            hide_dupes: false,
            missing_only: false,
            unplaced_items: Default::default(),
            hidden_dupes: Default::default(),
            rarity: 0,
        }
    }
}

const CLASSES: [&str; 10] = [
    "any class", "scout", "soldier", "pyro", "demoman", "heavy", "engineer", "medic", "sniper", "spy",
];

impl Filters {
    fn matches(&self, i: &ItemView) -> bool {
        if self.hide_dupes && self.hidden_dupes.contains(&i.id) {
            return false;
        }
        // MISSING FROM PLAN is a filter like any other: it takes part in `matches`, so the
        // CURRENT bag gathers what it matches onto the first pages instead of blanking the
        // non-matching cells in place and leaving the layout intact.
        if self.missing_only && !self.unplaced_items.contains(&i.id) {
            return false;
        }

        let text = self.text.to_lowercase();
        if !text.is_empty() {
            // The game searches the whole localized description, not just the title:
            // "Ubers", "damage" and attribute text all find their items.
            let haystack = i.name.to_lowercase()
                + " "
                + &i.weapon.to_lowercase()
                + " "
                + &i.class.to_lowercase()
                + " "
                + &i.slot.to_lowercase()
                + " "
                + &i.desc.to_lowercase()
                + " "
                + &i.info.iter().map(|s| s.to_lowercase()).collect::<Vec<_>>().join(" ");
            if !haystack.contains(&text) {
                return false;
            }
        }
        if !self.quality.test(i.quality) {
            return false;
        }
        let kind_ok = match self.kind {
            0 => true,
            1 => i.kind == Kind::Weapon,
            2 => i.kind == Kind::Cosmetic,
            3 => i.kind == Kind::Crate,
            4 => i.kind == Kind::Tool,
            _ => i.kind == Kind::Other,
        };
        if !kind_ok {
            return false;
        }
        if self.class > 0 && !i.class.to_lowercase().contains(CLASSES[self.class]) {
            return false;
        }
        if self.craftable_only && i.craftable != Some(true) {
            return false;
        }
        if self.tradable_only && i.tradable != Some(true) {
            return false;
        }
        if self.halloween_only && !i.halloween {
            return false;
        }
        true
    }
}

// --------------------------------------------------------------------- app

struct App {
    /// frames drawn so far; ui-diag.txt is written once the scale has settled
    diag_frames: u32,
    /// frames drawn in screenshot mode; TF_SORTER_SHOT=path asks for one frame's pixels
    shot_frames: u32,
    /// the zoom currently applied to the context
    zoom_applied: f32,
    /// the start-up text probe runs once, when the monitor scale is known
    auto_zoom_done: bool,
    qualities: Vec<u32>,
    rx: Receiver<UiMsg>,
    tx: Sender<Command>,
    req_tx: Sender<IconRequest>,
    icon_rx: Receiver<(u64, u32, u32, Vec<u8>)>,
    store: Arc<IconStore>,
    requested: Arc<Requested>,
    textures: HashMap<u64, egui::TextureHandle>,

    plan: Option<Plan>,
    editor: Option<Editor>,
    tab: Tab,
    page_live: u32,
    page_plan: u32,
    /// last filter signature seen, so a filter change can jump CURRENT back to page 1
    filter_sig: String,
    /// when the settings SAVE button was last pressed (0 = never)
    key_saved_at: f64,
    log: String,
    error: Option<String>,
    confirming: bool,
    /// an Apply is in flight — the button is disabled until the worker replies
    applying: bool,
    /// page button under the cursor while dragging, and when it was entered
    page_hover: Option<(u32, f64)>,
    filters: Filters,
    dest_page: u32,
    sort_desc: bool,
    message: String,
    /// when the planned layout was last written to disk
    last_plan_save: std::time::Instant,
    settings: crate::settings::Settings,
    show_settings: bool,

    // ---------------- GC item actions (opt-in, confirm-before-send)
    show_actions: bool,
    /// The action the user has reviewed and is about to send. Nothing reaches the GC
    /// until the second click in the confirmation panel.
    pending_action: Option<crate::actions::Action>,
    pending_tool: Option<PendingTool>,
    /// Confirmation gate for the destructive auto-craft batch.
    pending_auto: bool,
    action_busy: bool,
    action_report: Option<crate::actions::ActionReport>,
    action_log: Vec<String>,
    /// Sequence of the last command we sent, and the reply we are waiting for.
    sent_epoch: u64,
    awaiting_seq: Option<u64>,
    /// Advanced raw-packet form, hidden behind its own toggle.
    raw_enabled: bool,
    form_action: ActionKind,
    form_item: String,
    form_tool: String,
    form_ids: String,
    form_extra: String,
    form_name: String,
    form_attribute: act::RemovableAttribute,
    raw_msg_type: String,
    raw_hex: String,
    raw_protobuf: bool,
    form_error: String,
}

impl App {
    fn new(
        rx: Receiver<UiMsg>,
        tx: Sender<Command>,
        req_tx: Sender<IconRequest>,
        icon_rx: Receiver<(u64, u32, u32, Vec<u8>)>,
        store: Arc<IconStore>,
    ) -> Self {
        let settings = crate::settings::load(&crate::settings::path());
        App {
            rx,
            tx,
            req_tx,
            icon_rx,
            store,
            requested: Arc::new(Requested::default()),
            textures: HashMap::new(),
            plan: None,
            qualities: Vec::new(),
            editor: None,
            tab: Tab::Planned,
            page_live: 1,
            page_plan: 1,
            filter_sig: String::new(),
            key_saved_at: 0.0,
            log: "CONNECTING TO THE GC...".into(),
            error: None,
            confirming: false,
            applying: false,
            page_hover: None,
            filters: Filters::default(),
            dest_page: 3,
            sort_desc: false,
            message: String::new(),
            diag_frames: 0,
            shot_frames: 0,
            zoom_applied: settings.zoom,
            auto_zoom_done: false,
            last_plan_save: std::time::Instant::now(),
            settings,
            show_settings: std::env::var("TF2SORTER_SETTINGS").is_ok(),
            show_actions: false,
            pending_action: None,
            pending_tool: None,
            pending_auto: false,
            action_busy: false,
            action_report: None,
            action_log: Vec::new(),
            sent_epoch: 0,
            awaiting_seq: None,
            raw_enabled: false,
            form_action: ActionKind::Use,
            form_item: String::new(),
            form_tool: String::new(),
            form_ids: String::new(),
            form_extra: String::new(),
            form_name: String::new(),
            form_attribute: act::RemovableAttribute::Paint,
            raw_msg_type: String::new(),
            raw_hex: String::new(),
            raw_protobuf: false,
            form_error: String::new(),
        }
    }

    fn apply_theme(&self, ctx: &egui::Context) {
        install_theme(ctx, self.settings.zoom);
    }

    /// Install a plan and everything derived from it.
    ///
    /// The quality filter menu is built from `qualities`, so it must be refreshed wherever a
    /// plan arrives - both the live worker (via `poll`) and the demo (which used to assign
    /// `self.plan` directly, leaving the menu empty).
    fn set_plan(&mut self, plan: Plan) {
        self.qualities = distinct_qualities(&plan.items);
        self.plan = Some(plan);
    }

    /// Call just before sending a worker command. The worker echoes the same sequence
    /// in its reply, so unrelated plan messages cannot re-enable a busy button.
    fn selected_ids(&self) -> Vec<u64> {
        let mut ids: Vec<u64> = self
            .editor
            .as_ref()
            .map(|e| e.selection.iter().copied().collect())
            .unwrap_or_default();
        ids.sort_unstable();
        ids
    }

    fn mark_command_sent(&mut self) {
        self.sent_epoch += 1;
        self.awaiting_seq = Some(self.sent_epoch);
    }

    fn poll(&mut self, ctx: &egui::Context) {
        loop {
            match self.rx.try_recv() {
                Ok(msg) => {
                    // Only the reply to the command we are waiting for clears a busy
                    // flag. Unrelated plan messages and connection retries must not.
                    if self.awaiting_seq.is_some_and(|seq| msg.epoch == seq) {
                        self.applying = false;
                        self.action_busy = false;
                        self.awaiting_seq = None;
                    }
                    if let Some(plan) = msg.plan {
                        // a plan that came back from Apply is the new truth: rebuild
                        // the editor even if it was dirty, or the Apply button (and
                        // its confirm dialog) never goes away
                        let rebuild = msg.applied
                            || msg.reloaded
                            || msg.actioned
                            || !self.editor.as_ref().map(|e| e.is_dirty()).unwrap_or(false);
                        let pages = plan.slots.div_ceil(PER_PAGE).max(plan.pages).max(1);
                        self.page_plan = self.page_plan.clamp(1, pages);
                        if rebuild {
                            let mut editor = Editor::from_plan(&plan);
                            // Restore the saved layout only on the first plan of a session.
                            // After Reload or a GC action it can reference items that no
                            // longer exist, and would bring back edits the user discarded.
                            if !msg.applied && !msg.reloaded && !msg.actioned {
                                if let Some(saved) = crate::planned::load(&crate::planned::path()) {
                                    if let Some(n) = crate::planned::apply(&mut editor, &saved) {
                                        self.message =
                                            format!("RESTORED THE PLANNED LAYOUT ({n} ITEMS)");
                                    }
                                }
                            }
                            self.editor = Some(editor);
                        }
                        if msg.applied {
                            crate::planned::clear(&crate::planned::path());
                        }
                        self.set_plan(plan);
                        self.error = None;
                        self.log = "ready".into();
                    }
                    if let Some(l) = msg.log {
                        self.log = l;
                    }
                    if let Some(report) = msg.action_report {
                        let text = report.format();
                        self.action_log.push(text);
                        if self.action_log.len() > 20 {
                            self.action_log.remove(0);
                        }
                        self.action_report = Some(report);
                        self.action_busy = false;
                    }
                    if msg.error.is_some() {
                        self.error = msg.error;
                        self.log = "error".into();
                    }
                }
                Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
            }
        }

        loop {
            match self.icon_rx.try_recv() {
                Ok((key, w, h, rgba)) => {
                    if w == 0 || h == 0 || rgba.is_empty() {
                        // Failed fetch: allow a retry on a later frame.
                        self.requested.release(key);
                        continue;
                    }
                    let img =
                        egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
                    let tex =
                        ctx.load_texture(format!("icon_{key}"), img, egui::TextureOptions::LINEAR);
                    self.textures.insert(key, tex);
                    ctx.request_repaint();
                }
                Err(_) => break,
            }
        }
    }

    /// Where this item's icon comes from: the VPK when Valve shipped a texture,
    /// otherwise Steam's CDN.
    fn icon_key(store: &IconStore, it: &ItemView) -> Option<(u64, crate::icons::IconSource)> {
        let vpk_ok = !it.icon.is_empty() && store.has(&it.icon);
        let pick = pick_icon(it, vpk_ok)?;
        Some((
            pick.0,
            match pick.1 {
                IconPick::Vpk(path) => crate::icons::IconSource::Vpk(path),
                IconPick::Url(url, fallback) => {
                    crate::icons::IconSource::Url { url, fallback }
                }
            },
        ))
    }

    fn tex(&self, it: &ItemView) -> Option<&egui::TextureHandle> {
        Self::icon_key(&self.store, it).and_then(|(k, _)| self.textures.get(&k))
    }

    /// The key typed into settings wins, then the environment / key file.
    fn api_key(&self) -> Option<String> {
        let typed = self.settings.web_api_key.trim();
        if !typed.is_empty() {
            return Some(typed.to_string());
        }
        steam_api_key()
    }

    fn want_icons(&mut self, wanted: Vec<(u64, crate::icons::IconSource)>) {
        for (key, source) in wanted {
            if self.textures.contains_key(&key) || !self.requested.claim(key) {
                continue;
            }
            let _ = self.req_tx.send(IconRequest { key, source });
        }
    }
}

// ------------------------------------------------------------ cell painting

/// TF2's page selector, from CBackpackPanel::PerformLayout and the
/// backpackpanel.res keys: page_button_per_row 20, x/y delta 3, height 13,
/// bar width = 2*|item_xpos_offcenter_a| (i.e. the item grid width).
/// Prev/Next are commented out in the .res — Valve replaced them with numbered
/// buttons in the April 1 2014 patch.
///
/// Text colour encodes occupancy (SetPageButtonTextColorBasedOnContents):
///   empty -> TanDarker, partial -> (170,161,137), full -> TanLight,
///   current page background -> TFOrange (145,73,59).


/// Every distinct quality in a bag, ascending. The quality filter menu is built from this,
/// so it always offers exactly the qualities the loaded backpack contains.
pub fn distinct_qualities(items: &[crate::pipeline::ItemView]) -> Vec<u32> {
    let mut q: Vec<u32> = items.iter().map(|i| i.quality).collect();
    q.sort_unstable();
    q.dedup();
    q
}

/// Page-strip layout: how many buttons per row and how many rows.
///
/// TF2 shows at most 20 page buttons per row, and rows are kept **even** - 80 pages is
/// 4 rows of 20, never 27/27/26. So: cap at 20 (or whatever fits at the minimum button
/// width), then prefer the largest per-row count that divides the page count exactly;
/// only fall back to a balanced split when the count is prime-ish.
fn pager_layout(pages: u32, width: f32) -> (usize, usize) {
    const GAP: f32 = 3.0;
    // TF2's page strip uses ~25 px buttons, 13 px tall and 3 px apart, 20 per row.
    const MIN_W: f32 = 25.0;
    const MAX_PER_ROW: usize = 20;

    let total = pages.max(1) as usize;
    let fit = (((width + GAP) / (MIN_W + GAP)).floor() as usize).max(1);
    let cap = fit.min(MAX_PER_ROW);
    if total <= cap {
        return (total.max(1), 1);
    }
    let rows_wanted = total.div_ceil(cap).max(1);
    let balanced = total.div_ceil(rows_wanted).max(1);
    let per_row = (balanced..=cap)
        .rev()
        .find(|n| total % n == 0)
        .unwrap_or(balanced);
    (per_row, total.div_ceil(per_row).max(1))
}

fn pager(ui: &mut egui::Ui, page: &mut u32, pages: u32, occ: &[u32], width: f32, pad_x: f32) -> Option<u32> {
    const GAP: f32 = 3.0;
    const H: f32 = 13.0;
    let mut hovered = None;

    let total = pages as usize;
    let (per_row, rows) = pager_layout(pages, width);
    for row in 0..rows {
        let start = row * per_row;
        let count = total.saturating_sub(start).min(per_row);
        if count == 0 {
            continue;
        }
        // width per button is fixed by the row the strip was laid out for, so a short
        // last row keeps the same button size instead of stretching its buttons
        let w = (width - GAP * (per_row.saturating_sub(1)) as f32) / per_row as f32;
        ui.horizontal(|ui| {
            ui.add_space(pad_x);
            ui.spacing_mut().item_spacing.x = GAP;
            for i in 0..count {
                let idx = start + i;
                let p = (idx + 1) as u32;
                let (rect, resp) =
                    ui.allocate_exact_size(egui::vec2(w, H), egui::Sense::click());
                let selected = p == *page;
                let n = occ.get(idx).copied().unwrap_or(0);

                let bg = if selected {
                    egui::Color32::from_rgb(145, 73, 59)
                } else if resp.contains_pointer() {
                    egui::Color32::from_rgb(58, 53, 50)
                } else {
                    egui::Color32::from_rgb(28, 26, 25)
                };
                ui.painter()
                    .rect_filled(rect, egui::CornerRadius::same(2), bg);

                let text_color = if n == 0 {
                    egui::Color32::from_rgb(118, 110, 90)
                } else if n >= crate::editor::SLOTS_PER_PAGE {
                    egui::Color32::from_rgb(235, 226, 202)
                } else {
                    egui::Color32::from_rgb(170, 161, 137)
                };
                ui.painter().text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    format!("{p}"),
                    egui::FontId::proportional(11.0),
                    text_color,
                );
                if resp.contains_pointer() {
                    hovered = Some(p);
                }
                if resp.clicked() {
                    *page = p;
                }
                if n > 0 {
                    resp.on_hover_text(egui::RichText::new(format!("{n} items")).size(11.0));
                }
            }
        });
    }
    hovered
}

/// TF2-style item tooltip: quality-coloured name, type line, description and
/// the craftable/tradable flags. Used by both panels so the live backpack is
/// readable too.
fn item_tooltip(ui: &mut egui::Ui, it: &ItemView, slot: Option<u32>) {
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new(it.name.to_uppercase())
                .strong()
                .size(13.0)
                .color(item_color(it)),
        );
    });
    // the quality name matters (a strange weapon reads nothing like a unique one).
    // Everything here is uppercased on purpose: TF2 Build has no lowercase set, and its
    // lowercase 'w' is a stylistic double-V - only the capital W is the real glyph.
    let quality = match &it.grade {
        Some(g) => crate::schema::grade_name(g)
            .map(|name| format!("{name} GRADE"))
            .unwrap_or_else(|| quality_label(it.quality).to_uppercase()),
        // a decorated weapon shows its grade or wear, never the word "DECORATED"
        None if it.quality == crate::rules::QUALITY_DECORATED => it
            .grade
            .as_deref()
            .and_then(crate::schema::grade_name)
            .map(|g| g.to_uppercase())
            .unwrap_or_else(|| it.wear.to_uppercase()),
        // a strange weapon is named for its rank: Unremarkable, Gore-Spattered, Hale's Own
        None if it.quality == crate::rules::QUALITY_STRANGE => it
            .strange_rank
            .as_deref()
            .map(|r| r.to_uppercase())
            .unwrap_or_else(|| quality_label(it.quality).to_uppercase()),
        None => quality_label(it.quality).to_uppercase(),
    };
    // A skin replaces the item name in the cell, so the weapon type belongs here.
    // skip empty fields: a tool has no slot, and "ALL-CLASS -- - SLOT 246" reads broken
    let mut parts: Vec<String> = vec![quality, it.class.to_uppercase()];
    if !it.weapon.is_empty() && it.weapon != it.name {
        parts.insert(1, it.weapon.to_uppercase());
    }
    if !it.slot.is_empty() {
        parts.push(it.slot.to_uppercase());
    }
    parts.retain(|p| !p.trim().is_empty() && p.trim() != "-");
    if let Some(slot) = slot {
        parts.push(format!("SLOT {slot}"));
    }
    let kind_line = parts.join(" - ");
    ui.label(
        egui::RichText::new(kind_line)
            .size(11.0)
            .color(egui::Color32::from_rgb(170, 161, 137)),
    );
    // the lines the game prints under the name: level and type, spells, killstreak,
    // strange counters. TF2 draws these in its pale blue.
    for line in &it.info {
        ui.label(
            egui::RichText::new(line)
                .size(11.0)
                .color(egui::Color32::from_rgb(160, 190, 220)),
        );
    }
    if !it.desc.is_empty() {
        ui.add_space(2.0);
        ui.label(
            egui::RichText::new(&it.desc)
                .size(11.0)
                .color(egui::Color32::from_rgb(235, 226, 202)),
        );
    }
    ui.add_space(2.0);
    // only the tags the data actually gives us: an item with no evidence gets no claim
    let mut flags = Vec::new();
    for (value, yes, no) in [
        (it.craftable, "CRAFTABLE", "NOT CRAFTABLE"),
        (it.tradable, "TRADABLE", "NOT TRADABLE"),
        (it.marketable, "MARKETABLE", "NOT MARKETABLE"),
    ] {
        match value {
            Some(true) => flags.push(yes),
            Some(false) => flags.push(no),
            None => {}
        }
    }
    // usable items carry their remaining charges in `quantity`: dueling mini-games 5,
    // noise makers 25 (Valve's own WebAPI calls this the item's "uses")
    let flags_line = if it.uses > 1 {
        format!(
            "{} - {} USES LEFT",
            flags.join(" - "),
            it.uses
        )
    } else {
        flags.join(" - ")
    };
    ui.label(
        egui::RichText::new(flags_line)
            .size(11.0)
            .color(egui::Color32::from_rgb(150, 142, 122)),
    );
}

/// Shorten an item name to the cell width, preferring a word boundary.
fn fit_label(painter: &egui::Painter, max_w: f32, text: &str, size: f32) -> String {
    let font = egui::FontId::proportional(size);
    let width = |s: &str| {
        painter
            .layout_no_wrap(s.to_owned(), font.clone(), egui::Color32::WHITE)
            .rect
            .width()
    };
    if width(text) <= max_w {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    let (mut lo, mut hi) = (0usize, chars.len());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let candidate: String = chars[..mid].iter().collect::<String>() + "..";
        if width(&candidate) <= max_w {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    if lo == 0 {
        return "..".to_string();
    }
    let mut s: String = chars[..lo].iter().collect();
    if let Some(pos) = s.rfind(' ') {
        if pos * 2 >= lo {
            s.truncate(pos);
        }
    }
    format!("{}..", s.trim_end_matches([' ', ',', '.', '-']))
}

/// Visual state of one backpack cell, mirroring TF2's own slot states.
#[derive(Clone, Copy, Default)]
struct CellState {
    selected: bool,
    hovered: bool,
    /// filtered out by the current search/filter — TF2 greys these
    dim: bool,
    /// in the live bag but not in the plan yet (empty-plan mode) - drawn with a bright ring
    missing: bool,
    show_rarity: u8,
}

fn paint_cell(
    painter: &egui::Painter,
    rect: egui::Rect,
    item: Option<&ItemView>,
    tex: Option<&egui::TextureHandle>,
    decal: Option<&egui::TextureHandle>,
    state: CellState,
    label_px: f32,
) {

    // "not in the plan yet" marker: a bright ring around the whole cell so the CURRENT side
    // shows at a glance what still has to be dragged over
    if state.missing {
        painter.rect_stroke(
            rect.shrink(1.0),
            2.0,
            egui::Stroke::new(2.0, egui::Color32::from_rgb(120, 210, 255)),
            egui::StrokeKind::Inside,
        );
    }
    // TF2's backpack slot: near-black well, brightening on hover, and a warm
    // cream frame + tint for the selection (BackpackItemSelectedBorder).
    let mut bg = if item.is_some() { SLOT_BG } else { SLOT_EMPTY };
    if state.hovered && item.is_some() {
        bg = (bg.0 + 22, bg.1 + 20, bg.2 + 18);
    }
    if state.selected {
        bg = (58, 52, 43);
    }
    painter.rect_filled(
        rect,
        egui::CornerRadius::same(2),
        egui::Color32::from_rgb(bg.0, bg.1, bg.2),
    );

    if let Some(it) = item {
        // A slot that the current filter excludes is dimmed as a whole in TF2: the icon,
        // the label *and* the quality tint/border. Only fading the icon left bright gold
        // Unique borders on filtered-out cosmetics, which read as if they still matched.
        let rarity = item_color(it);
        let rarity = if state.dim {
            let fade = |c: u8, b: u8| ((c as u32 * 26 + b as u32 * 74) / 100) as u8;
            egui::Color32::from_rgb(fade(rarity.r(), bg.0), fade(rarity.g(), bg.1), fade(rarity.b(), bg.2))
        } else {
            rarity
        };
        // The game draws only a rarity border texture, never a slot-wide tint.
        if let Some(t) = tex {
            let side = rect.height() - 14.0;
            let icon_rect = egui::Rect::from_center_size(
                egui::pos2(rect.center().x, rect.top() + 3.0 + side / 2.0),
                egui::vec2(side, side),
            );
            let tint = if state.dim {
                egui::Color32::from_gray(70)
            } else if state.hovered || state.selected {
                egui::Color32::WHITE
            } else {
                egui::Color32::from_gray(232)
            };
            painter.image(
                t.id(),
                icon_rect,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                tint,
            );
        }
        // Custom decal (Conscientious Objector / Flair!): TF2 draws it in the top-right
        // corner of the slot, so a painted objector is recognisable at a glance.
        if let Some(d) = decal {
            let side = (rect.width() * 0.41).clamp(12.0, 72.0);
            let pad = (rect.width() * 0.035).max(1.0);
            let br = egui::Rect::from_min_size(
                egui::pos2(rect.right() - side - pad, rect.top() + pad),
                egui::vec2(side, side),
            );
            painter.rect_filled(
                br,
                egui::CornerRadius::same(2),
                egui::Color32::from_black_alpha(170),
            );
            let tint = if state.dim {
                egui::Color32::from_gray(90)
            } else {
                egui::Color32::WHITE
            };
            painter.image(
                d.id(),
                br.shrink(1.5),
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                tint,
            );
            painter.rect_stroke(
                br,
                egui::CornerRadius::same(2),
                egui::Stroke::new(1.0, egui::Color32::from_rgb(35, 32, 30)),
                egui::StrokeKind::Inside,
            );
        } else if item.map(|i| i.decal.is_some()).unwrap_or(false) {
            // the item has a custom decal but its image is not loaded (no Steam Web API
            // key yet): a small corner mark still tells you the objector is painted
            let side = (rect.width() * 0.16).clamp(7.0, 18.0);
            let pad = (rect.width() * 0.035).max(1.0);
            let br = egui::Rect::from_min_size(
                egui::pos2(rect.right() - side - pad, rect.top() + pad),
                egui::vec2(side, side),
            );
            painter.rect_stroke(
                br,
                egui::CornerRadius::same(1),
                egui::Stroke::new(1.0, egui::Color32::from_rgb(235, 226, 202)),
                egui::StrokeKind::Inside,
            );
        }
        let show_rarity = state.show_rarity > 0
            && (state.show_rarity == 1 || it.marketable == Some(true));
        if show_rarity && !state.selected {
            painter.rect_stroke(
                rect,
                egui::CornerRadius::same(2),
                egui::Stroke::new(2.0, rarity),
                egui::StrokeKind::Inside,
            );
        }
        // Uppercase at draw time: TF2 Build's lowercase 'w' is a double-V, only the
        // capital W is the real glyph. Names come from Valve in title case.
        let display_name = it.name.to_uppercase();
        let name = fit_label(painter, rect.width() - 8.0, &display_name, label_px);
        let text_color = if state.dim {
            egui::Color32::from_rgb(96, 92, 85)
        } else if state.selected {
            egui::Color32::from_rgb(252, 246, 224)
        } else {
            egui::Color32::from_rgb(210, 204, 192)
        };
        painter.text(
            egui::pos2(rect.center().x + 1.0, rect.bottom() - 1.0),
            egui::Align2::CENTER_BOTTOM,
            &name,
            egui::FontId::proportional(label_px),
            egui::Color32::from_black_alpha(150),
        );
        painter.text(
            egui::pos2(rect.center().x, rect.bottom() - 2.0),
            egui::Align2::CENTER_BOTTOM,
            name,
            egui::FontId::proportional(label_px),
            text_color,
        );
    }

    if state.hovered && !state.selected {
        painter.rect_stroke(
            rect,
            egui::CornerRadius::same(2),
            egui::Stroke::new(1.0, egui::Color32::from_rgb(120, 110, 92)),
            egui::StrokeKind::Inside,
        );
    }

    if state.selected {
        // soft outer glow, then the crisp cream frame — the two-layer look the
        // game's BackpackItemSelectedBorder gives a picked-up slot
        painter.rect_stroke(
            rect.expand(2.0),
            egui::CornerRadius::same(3),
            egui::Stroke::new(3.0, egui::Color32::from_rgba_unmultiplied(250, 242, 214, 70)),
            egui::StrokeKind::Outside,
        );
        painter.rect_stroke(
            rect.shrink(1.0),
            egui::CornerRadius::same(2),
            egui::Stroke::new(2.0, egui::Color32::from_rgb(250, 242, 214)),
            egui::StrokeKind::Inside,
        );
    }
}


/// Write egui's live font atlas and per-glyph cell stats to disk (debug switch
/// `TF2VP_DUMP_ATLAS=1`). Used to tell a bad rasterised cell apart from bad UVs.
fn dump_font_atlas(ctx: &egui::Context) {
    use std::io::Write;

    // allocate the cells we want to inspect (layout does the rasterising)
    let mut galleys = Vec::new();
    for (label, px) in [("weapon", 9.0f32), ("weapon", 11.0), ("weapon", 12.0), ("weapon", 13.0), ("weapon", 14.0), ("weapon", 15.0), ("WEAPON", 14.0)] {
        let g = ctx.fonts(|f| {
            f.layout_no_wrap(label.to_owned(), egui::FontId::proportional(px), egui::Color32::WHITE)
        });
        galleys.push((format!("{label}@{px}"), g));
    }

    let img = ctx.fonts(|f| f.image());
    let (w, h) = (img.size[0], img.size[1]);

    let mut out = image::GrayImage::new(w as u32, h as u32);
    for y in 0..h {
        for x in 0..w {
            let v = (img.pixels[y * w + x].clamp(0.0, 1.0) * 255.0) as u8;
            out.put_pixel(x as u32, y as u32, image::Luma([v]));
        }
    }
    let _ = out.save("atlas_live.png");

    let Ok(mut f) = std::fs::File::create("atlas_glyphs.txt") else { return };
    let _ = writeln!(f, "atlas {w}x{h}  pixels_per_point={}", ctx.pixels_per_point());
    for (label, g) in &galleys {
        let _ = writeln!(f, "
{label}  galley {:.1}x{:.1}", g.size().x, g.size().y);
        for row in &g.rows {
            for gl in &row.glyphs {
                let (x0, y0) = (gl.uv_rect.min[0] as usize, gl.uv_rect.min[1] as usize);
                let (x1, y1) = (gl.uv_rect.max[0] as usize, gl.uv_rect.max[1] as usize);
                let (cw, ch) = (x1.saturating_sub(x0), y1.saturating_sub(y0));
                let mut touched = 0usize;
                let mut mean = 0.0f32;
                for y in y0..y1.min(h) {
                    for x in x0..x1.min(w) {
                        let v = img.pixels[y * w + x];
                        mean += v;
                        if v > 0.05 {
                            touched += 1;
                        }
                    }
                }
                let area = (cw * ch).max(1) as f32;
                let _ = writeln!(
                    f,
                    "  '{}' cell ({x0},{y0})-({x1},{y1}) {cw}x{ch}  size={:.1}x{:.1}  adv={:.1}  touched {:.0}%  mean {:.2}",
                    gl.chr, gl.uv_rect.size.x, gl.uv_rect.size.y, gl.advance_width,
                    touched as f32 / area * 100.0, mean / area
                );
            }
        }
    }
}


/// One row of a combo popup.
///
/// Painted directly instead of via `SelectableLabel`: that widget lays the text out through
/// `WidgetText::into_galley` inside the popup's layer, and the TF2 Build W comes out as a
/// filled block there. `Painter::text` takes the same path as a plain label, which renders
/// the W correctly, so the row is drawn by hand.
fn popup_row(ui: &mut egui::Ui, selected: bool, label: &str) -> bool {
    let height = 16.0;
    let (rect, resp) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), height),
        egui::Sense::click(),
    );
    if selected {
        ui.painter().rect_filled(rect, 2.0, egui::Color32::from_rgb(145, 73, 59));
    } else if resp.hovered() {
        ui.painter().rect_filled(rect, 2.0, egui::Color32::from_rgb(58, 52, 48));
    }
    let color = if selected {
        egui::Color32::from_rgb(255, 246, 226)
    } else {
        ui.visuals().text_color()
    };
    ui.painter().text(
        rect.left_center() + egui::vec2(5.0, 0.0),
        egui::Align2::LEFT_CENTER,
        label,
        egui::FontId::proportional(11.0),
        color,
    );
    resp.clicked()
}



/// Window / taskbar icon, embedded at build time from `assets/icon-256.png`.
fn app_icon() -> egui::IconData {
    const PNG: &[u8] = include_bytes!("../../assets/icon-256.png");
    match image::load_from_memory(PNG) {
        Ok(img) => {
            let img = img.to_rgba8();
            let (width, height) = img.dimensions();
            egui::IconData { rgba: img.into_raw(), width, height }
        }
        Err(_) => egui::IconData { rgba: vec![0; 4], width: 1, height: 1 },
    }
}

/// The UI typeface, looked up from the repo root or from `app/` (where `cargo run` starts).
/// Falls back to egui's own font when `assets/` is absent.
fn load_font() -> std::io::Result<Vec<u8>> {
    // embedded first: a standalone exe then needs no assets/ folder at all
    const EMBEDDED: &[u8] = include_bytes!("../../assets/tf2build-fixed.ttf");
    if !EMBEDDED.is_empty() {
        return Ok(EMBEDDED.to_vec());
    }
    let mut last = None;
    for root in ["assets", "../assets"] {
        for name in ["tf2build-fixed.ttf", "tf2build-clean.ttf", "tf2build.ttf"] {
            match std::fs::read(format!("{root}/{name}")) {
                Ok(bytes) => return Ok(bytes),
                Err(e) => last = Some(e),
            }
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("no font in assets/")))
}

/// Fonts, zoom and palette, applied once at startup.
///
/// The theme is **pinned to dark**: egui 0.31 follows the OS by default, and `set_visuals`
/// only fills in whichever theme is active. On a Windows box in light mode that left the
/// panels dark (explicit fills) while every button, checkbox and text field came out white.
/// The fonts alone, so a zoom change can hand egui a brand new atlas instead of leaving
/// glyphs behind from the old scale.
fn build_fonts() -> egui::FontDefinitions {
    let mut fonts = egui::FontDefinitions::default();
    if std::env::var_os("TF2SORTER_NO_FONT").is_none() {
        // tf2build-fixed.ttf is the same face with every glyph re-emitted by pathops
        // (no self-intersections, no stale hinting), which is what stops the W losing a
        // stroke at UI sizes.
        if let Ok(bytes) = load_font() {
            fonts.font_data.insert(
                "tf2build".to_owned(),
                std::sync::Arc::new(egui::FontData::from_owned(bytes)),
            );
            for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
                if let Some(f) = fonts.families.get_mut(&family) {
                    f.insert(0, "tf2build".to_owned());
                }
            }
        }
    }
    fonts
}


/// uv size of the first glyph of `text`, rendered at `size` in this context.
fn glyph_uv(ctx: &egui::Context, text: &str, size: f32) -> Option<(u32, u32)> {
    let job = egui::text::LayoutJob::single_section(
        text.to_owned(),
        egui::TextFormat {
            font_id: egui::FontId::proportional(size),
            color: egui::Color32::WHITE,
            ..Default::default()
        },
    );
    let galley = ctx.fonts(|f| f.layout_job(job));
    let g = galley.rows.first()?.glyphs.first()?;
    Some((
        g.uv_rect.size.x.round() as u32,
        g.uv_rect.size.y.round() as u32,
    ))
}

/// Does text at this *pixel scale* rasterise for real? A character the font does not have
/// comes out as the hatched replacement box, and at some scales the W comes out empty; both
/// are caught here by comparing against a character that is guaranteed missing (a snowman).
fn renders_cleanly_at(ppp: f32) -> bool {
    let ctx = egui::Context::default();
    ctx.set_fonts(build_fonts());
    ctx.set_pixels_per_point(ppp);
    let mut clean = false;
    let _ = ctx.run(Default::default(), |ctx| {
        clean = true;
        for size in [11.0f32, 12.0, 15.0] {
            let box_uv = glyph_uv(ctx, "\u{2603}", size);
            for ch in ['W', 'A', 'M', 'E', 'R', 'S', 'G', '0', '-', 'T'] {
                match glyph_uv(ctx, &ch.to_string(), size) {
                    None => clean = false,
                    Some((0, _)) | Some((_, 0)) => clean = false,
                    Some(u) if Some(u) == box_uv => clean = false,
                    Some((w, h)) if ch == 'W' && (w <= h || w < 5) => clean = false,
                    Some(_) => {}
                }
            }
        }
    });
    clean
}

/// The zoom to run at on a monitor whose own scale is `native`: the saved zoom when
/// `native * zoom` renders cleanly, else the nearest step either side that does.
pub fn pick_zoom(settings: &crate::settings::Settings, native: f32) -> f32 {
    let native = native.max(0.5);
    let saved = settings.zoom.clamp(0.7, 2.0);
    if renders_cleanly_at(native * saved) {
        return saved;
    }
    let mut steps: Vec<f32> = [1.15f32, 1.2, 1.25, 1.3, 1.1, 1.35, 1.05, 1.4, 1.0, 1.5, 1.6, 0.9]
        .into_iter()
        .collect();
    steps.sort_by(|a, b| {
        (a - saved)
            .abs()
            .partial_cmp(&(b - saved).abs())
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    for zoom in steps {
        if renders_cleanly_at(native * zoom) {
            return zoom;
        }
    }
    saved
}

fn install_theme(ctx: &egui::Context, zoom: f32) {
    ctx.set_fonts(build_fonts());
    // One zoom, set before the first frame. Changing it later rebuilds the atlas, so the
    // slider path re-installs the fonts at the same time (see `apply_zoom`).
    ctx.set_zoom_factor(zoom);

    ctx.set_theme(egui::ThemePreference::Dark);

    let mut v = egui::Visuals::dark();
    v.panel_fill = egui::Color32::from_rgb(PANEL_BG.0, PANEL_BG.1, PANEL_BG.2);
    v.window_fill = v.panel_fill;
    v.extreme_bg_color = egui::Color32::from_rgb(22, 20, 19);
    ctx.set_visuals(v);
}


/// Which copies the "HIDE DUPLICATE WEAPONS" filter keeps out of sight.
///
/// One copy per defindex stays visible; the copy that is kept is the one you would want to
/// keep - **uncraftable first, then untradable** - so the craftable duplicates (the ones you
/// turn into metal) are the ones that disappear.
fn hidden_duplicate_weapons(items: &[crate::pipeline::ItemView]) -> std::collections::HashSet<u64> {
    use crate::rules::Kind;
    use std::collections::HashMap;

    let dupes = || {
        items
            .iter()
            .filter(|i| i.kind == Kind::Weapon && i.quality == 6)
    };

    // defindex -> (craftable, tradable, id) of the copy we keep. Lowest rank wins and
    // `false < true`, so an uncraftable copy beats a craftable one, then an untradable one.
    let mut keep: HashMap<u32, (bool, bool, u64)> = HashMap::new();
    for i in dupes() {
        // None ranks as "unknown" and sorts after false, so a copy the data pins down wins
        let rank = (
            i.craftable.unwrap_or(true),
            i.tradable.unwrap_or(true),
            i.id,
        );
        match keep.get(&i.defindex) {
            Some(best) if (best.0, best.1, best.2) <= rank => {}
            _ => {
                keep.insert(i.defindex, rank);
            }
        }
    }

    let kept: std::collections::HashSet<u64> = keep.values().map(|k| k.2).collect();
    dupes().filter(|i| !kept.contains(&i.id)).map(|i| i.id).collect()
}

impl App {

    /// Change the UI scale. The fonts are re-installed first: egui keeps glyphs cached
    /// against the atlas they were rasterised into, and rescaling without a fresh atlas is
    /// what produced the hatched boxes.
    fn apply_zoom(&mut self, ctx: &egui::Context) {
        if (self.settings.zoom - self.zoom_applied).abs() < 0.001 {
            return;
        }
        self.zoom_applied = self.settings.zoom;
        let zoom = self.settings.zoom.clamp(0.7, 2.0);
        ctx.set_fonts(build_fonts());
        ctx.set_zoom_factor(zoom);
    }

    /// Write the numbers that decide how glyphs are rasterised, once per run, so a machine
    /// with odd text can send a file instead of screenshots.
    fn write_diag_once(&mut self, ctx: &egui::Context) {
        // the monitor scale and the zoom only settle after a few frames
        self.diag_frames += 1;
        if self.diag_frames == 40 {
        let ppp = ctx.pixels_per_point();
        let native = ctx.native_pixels_per_point().unwrap_or(ppp);
        let screen = ctx.screen_rect();
        let text = format!(
            "version      {}
pixels_per_point  {ppp}
native ppp   {native}
zoom factor  {}
screen rect  {:.0}x{:.0} logical
feathering  {}
font         tf2build-fixed.ttf (embedded, unchanged since v0.2.1)
",
            env!("CARGO_PKG_VERSION"),
            ppp / native.max(0.01),
            screen.width(),
            screen.height(),
            !self.settings.sharp_text,
        );
        let _ = std::fs::create_dir_all("cache");
        let _ = std::fs::write("cache/ui-diag.txt", text);
        }
    }

}

impl eframe::App for App {

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // dev hook: TF_SORTER_SHOT=<png> renders a few frames, grabs the real framebuffer and
        // exits. Window-level screen grabs lie about this window (its surface is larger than
        // the window), so this is the only trustworthy way to measure the UI.
        if let Some(path) = std::env::var_os("TF_SORTER_SHOT") {
            self.shot_frames += 1;
            if self.shot_frames == 30 {
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
            }
            let shot = ctx.input(|i| {
                i.events.iter().find_map(|e| match e {
                    egui::Event::Screenshot { image, .. } => Some(image.clone()),
                    _ => None,
                })
            });
            if let Some(image) = shot {
                let [w, h] = image.size;
                let mut rgba = Vec::with_capacity(w * h * 4);
                for px in &image.pixels {
                    rgba.extend_from_slice(&[px.r(), px.g(), px.b(), px.a()]);
                }
                match image::RgbaImage::from_raw(w as u32, h as u32, rgba) {
                    Some(buf) => {
                        let _ = buf.save(std::path::Path::new(&path));
                        eprintln!("[shot] {w}x{h} -> {}", std::path::Path::new(&path).display());
                    }
                    None => eprintln!("[shot] buffer size mismatch"),
                }
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        // Sharp text = no glyph feathering. Some drivers sample the font atlas badly and
        // thin strokes come out hatched; solid glyphs are the way out.
        ctx.tessellation_options_mut(|o| {
            o.feathering = !self.settings.sharp_text;
        });
        if !self.auto_zoom_done {
            self.auto_zoom_done = true;
            if self.settings.auto_zoom {
                let native = ctx.native_pixels_per_point().unwrap_or(1.0).max(0.5);
                let wanted = pick_zoom(&self.settings, native);
                if (wanted - self.settings.zoom).abs() > 0.001 {
                    self.settings.zoom = wanted;
                }
            }
        }
        self.apply_zoom(ctx);
        self.write_diag_once(ctx);
        self.poll(ctx);
        // the settings popup closes on a click outside, but the click that opens it must not
        // count - so remember the state from before this frame handled any input
        // A new search or quality pick always lands on page 1 of the gathered results.
        let sig = self.filters.signature();
        if sig != self.filter_sig {
            self.filter_sig = sig;
            if self.filters.is_active() {
                self.page_live = 1;
                // in single view the filter only means anything on CURRENT, so switch to it
                if self.settings.layout == crate::settings::LayoutMode::Tabs {
                    self.tab = Tab::Current;
                }
            }
        }
        let settings_was_open = self.show_settings;
        if let Some(e) = &mut self.editor {
            e.overflow = self.settings.overflow;
        }
        // ctrl+z undo, ctrl+y / ctrl+r / ctrl+shift+z redo — but never steal the
        // shortcut from a text field (search box, API key, ACTIONS form).
        let (undo, redo) = if ctx.wants_keyboard_input() {
            (false, false)
        } else {
            ctx.input(|i| {
                let cmd = i.modifiers.command;
                let shift = i.modifiers.shift;
                (
                    cmd && !shift && i.key_pressed(egui::Key::Z),
                    cmd && (i.key_pressed(egui::Key::Y)
                        || i.key_pressed(egui::Key::R)
                        || (shift && i.key_pressed(egui::Key::Z))),
                )
            })
        };
        if let Some(e) = &mut self.editor {
            if undo && e.undo() {
                self.message = "UNDO".into();
            } else if redo && e.redo() {
                self.message = "REDO".into();
            }
        }
        // TF2's backpack shortcuts: PageUp/PageDown flip pages, X deletes the selected
        // item (through the normal confirm step), Escape cancels a pending tool or drag.
        if !ctx.wants_keyboard_input() {
            let (next, prev, delete, escape) = ctx.input(|i| {
                let cmd = i.modifiers.command;
                (
                    !cmd && i.key_pressed(egui::Key::PageDown),
                    !cmd && i.key_pressed(egui::Key::PageUp),
                    !cmd && i.key_pressed(egui::Key::X),
                    i.key_pressed(egui::Key::Escape),
                )
            });
            if next || prev {
                let pages = self.plan.as_ref().map(|p| p.pages.max(1)).unwrap_or(1);
                let page = if self.editor.is_some() {
                    &mut self.page_plan
                } else {
                    &mut self.page_live
                };
                if next {
                    *page = if *page >= pages { 1 } else { *page + 1 };
                } else {
                    *page = if *page <= 1 { pages } else { *page - 1 };
                }
            }
            if delete {
                if let Some(e) = &self.editor {
                    if let Some(&id) = e.selection.iter().next() {
                        self.pending_action = Some(crate::actions::Action::Delete { item: id });
                        self.show_actions = true;
                    }
                }
            }
            if escape {
                self.pending_tool = None;
                self.pending_action = None;
                if let Some(e) = &mut self.editor {
                    e.dragging = None;
                    e.selection.clear();
                }
            }
        }
        // remember the plan a couple of seconds after the last edit, so closing the window
        // (or a crash) never costs a whole rearrangement
        if let Some(e) = &self.editor {
            if e.is_dirty() && self.last_plan_save.elapsed() > std::time::Duration::from_secs(2) {
                if let Err(err) = crate::planned::save(&crate::planned::path(), e) {
                    eprintln!("[planned] save failed: {err}");
                }
                self.last_plan_save = std::time::Instant::now();
            }
        }
        if self.filters.hide_dupes {
            if let Some(plan) = &self.plan {
                self.filters.hidden_dupes = hidden_duplicate_weapons(&plan.items);
            }
        }
        self.filters.unplaced_items = self
            .editor
            .as_ref()
            .map(|e| e.unplaced())
            .unwrap_or_default();
        {
            // one-shot font atlas dump, only when explicitly asked for
            use std::sync::atomic::{AtomicU32, Ordering};
            static FRAME: AtomicU32 = AtomicU32::new(0);
            if FRAME.fetch_add(1, Ordering::Relaxed) == 4
                && std::env::var_os("TF2VP_DUMP_ATLAS").is_some()
            {
                dump_font_atlas(ctx);
            }
        }
        ctx.request_repaint_after(std::time::Duration::from_millis(200));

        // ---------- header
        egui::TopBottomPanel::top("top")
            .frame(egui::Frame::new().fill(egui::Color32::from_rgb(22, 20, 19)).inner_margin(5.0))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("TF2 INVENTORY MANAGER")
                            .strong()
                            .size(14.0)
                            .color(egui::Color32::from_rgb(235, 226, 208)),
                    );
                    ui.separator();
                    if let Some(p) = &self.plan {
                        ui.label(format!("{} items - {} slots - {} pages", p.items.len(), p.slots, p.pages));
                    }
                    if let Some(e) = &self.editor {
                        ui.separator();
                        ui.label(format!("{} selected", e.selection.len()));
                        if e.is_dirty() {
                            ui.label(
                                egui::RichText::new(format!("* {} changes unsaved", e.diff().len()))
                                    .color(egui::Color32::from_rgb(255, 200, 120)),
                            );
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Reload").clicked() {
                            self.mark_command_sent();
                            let _ = self.tx.send(Command::Reload);
                            self.log = "reloading...".into();
                        }
                        ui.label(egui::RichText::new(&self.message).size(11.0).weak());
                    });
                });
            });

        // ---------- filter / action bar
        egui::TopBottomPanel::bottom("bottom")
            .frame(egui::Frame::new().fill(egui::Color32::from_rgb(34, 31, 30)).inner_margin(6.0))
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(egui::RichText::new("FILTER").size(11.0).weak());
                    // No fixed height: a single-line field sizes itself to the galley plus
                    // these margins, and that is the only way its text ends up visually
                    // centred - with `add_sized([_, 20.0])` egui drew the text from the top
                    // of the box and left the slack underneath.
                    let search = ui.add(
                        egui::TextEdit::singleline(&mut self.filters.text)
                            .hint_text("name")
                            .font(egui::FontId::proportional(12.0))
                            .desired_width(104.0)
                            .margin(egui::Margin {
                                left: FIELD_INSET_LEFT,
                                right: FIELD_INSET_RIGHT,
                                top: 3,
                                bottom: 3,
                            }),
                    );
                    if !self.filters.text.is_empty() {
                        // `search.rect` is the INNER rect (egui returns `outer - margin`),
                        // so the frame's right edge is that plus the right margin. Every
                        // `right() - n` before this left the cross short of the edge.
                        let frame_right = search.rect.right() + f32::from(FIELD_INSET_RIGHT);
                        let spot = egui::Rect::from_center_size(
                            egui::pos2(frame_right - CROSS_INSET, search.rect.center().y),
                            egui::vec2(12.0, 14.0),
                        );
                        // `interact`, not `allocate_rect`: allocating would insert an
                        // 12x14 item into this wrapped row, so the whole bottom bar
                        // reflowed the moment the box had text in it.
                        let cross = ui.interact(
                            spot,
                            ui.id().with("filter-clear"),
                            egui::Sense::click(),
                        );
                        let color = if cross.hovered() {
                            egui::Color32::from_rgb(232, 226, 211)
                        } else {
                            egui::Color32::from_rgb(140, 132, 120)
                        };
                        let c = spot.center();
                        let r = 3.5;
                        let stroke = egui::Stroke::new(1.2, color);
                        let p = ui.painter();
                        p.line_segment([egui::pos2(c.x - r, c.y - r), egui::pos2(c.x + r, c.y + r)], stroke);
                        p.line_segment([egui::pos2(c.x + r, c.y - r), egui::pos2(c.x - r, c.y + r)], stroke);
                        if cross.on_hover_text("clear the search").clicked() {
                            self.filters.text.clear();
                        }
                    }
                    let qualities = self.qualities.clone();
                    egui::ComboBox::from_id_salt("q")
                        .width(110.0)
                        .selected_text(egui::RichText::new(self.filters.quality.label()).size(11.0))
                        .show_ui(ui, |ui| {
                            for f in QualityFilter::options(&qualities) {
                                if popup_row(ui, self.filters.quality == f, f.label()) {
                                    self.filters.quality = f;
                                }
                            }
                        });

                    egui::ComboBox::from_id_salt("k")
                        .width(95.0)
                        .selected_text(egui::RichText::new(["ANY KIND", "WEAPON", "COSMETIC", "CRATE", "TOOL", "OTHER"][self.filters.kind]).size(11.0))
                        .show_ui(ui, |ui| {
                            for (i, s) in ["ANY KIND", "WEAPON", "COSMETIC", "CRATE", "TOOL", "OTHER"].iter().enumerate() {
                                if popup_row(ui, self.filters.kind == i, s) {
                                    self.filters.kind = i;
                                }
                            }
                        });

                    egui::ComboBox::from_id_salt("c")
                        .width(95.0)
                        .selected_text(egui::RichText::new(CLASSES[self.filters.class].to_uppercase()).size(11.0))
                        .show_ui(ui, |ui| {
                            for (i, s) in CLASSES.iter().enumerate() {
                                let label = s.to_uppercase();
                                if popup_row(ui, self.filters.class == i, &label) {
                                    self.filters.class = i;
                                }
                            }
                        });

                    labelled_check(ui, &mut self.filters.craftable_only, "CRAFTABLE");
                    labelled_check(ui, &mut self.filters.tradable_only, "TRADABLE");
                    labelled_check(ui, &mut self.filters.halloween_only, "HALLOWEEN");
                    labelled_check(ui, &mut self.filters.hide_dupes, "HIDE DUPLICATE WEAPONS").on_hover_ui(|ui| {
                            paint_text(
                                ui,
                                "SHOWS ONE COPY OF EACH UNIQUE WEAPON; KEEPS THE UNCRAFTABLE / UNTRADABLE COPY",
                                11.0,
                                egui::Color32::from_rgb(235, 226, 202),
                                320.0,
                            );
                        });
                    labelled_check(ui, &mut self.filters.missing_only, "MISSING FROM PLAN")
                        .on_hover_ui(|ui| {
                            paint_text(
                                ui,
                                "SHOWS ONLY THE LIVE ITEMS THAT ARE NOT IN THE PLAN YET - USE IT TO FIND WHAT IS LEFT AFTER A CLEAR",
                                11.0,
                                egui::Color32::from_rgb(235, 226, 202),
                                340.0,
                            );
                        });
                    egui::ComboBox::from_id_salt("rarity")
                        .width(120.0)
                        .selected_text(
                            egui::RichText::new(
                                ["RARITY: OFF", "RARITY: ALL", "RARITY: MARKETABLE"][
                                    self.filters.rarity as usize
                                ],
                            )
                            .size(11.0),
                        )
                        .show_ui(ui, |ui| {
                            for (i, s) in ["RARITY: OFF", "RARITY: ALL", "RARITY: MARKETABLE"]
                                .iter()
                                .enumerate()
                            {
                                if popup_row(ui, self.filters.rarity as usize == i, s) {
                                    self.filters.rarity = i as u8;
                                }
                            }
                        });
                    ui.separator();
                    let remember_before = self.settings.remember_layout;
                    labelled_check(ui, &mut self.settings.remember_layout, "REMEMBER LAYOUT");
                    if self.settings.remember_layout != remember_before {
                        if let Err(err) =
                            crate::settings::save(&crate::settings::path(), &self.settings)
                        {
                            eprintln!("[settings] save failed: {err}");
                        }
                    }

                    ui.separator();
                    // The button selects whatever passes the filters above, so name it after
                    // what it will actually do: with no filters that is every item.
                    let filtered = !self.filters.text.is_empty()
                        || self.filters.quality.id.is_some()
                        || self.filters.kind != 0
                        || self.filters.class != 0
                        || self.filters.craftable_only
                        || self.filters.tradable_only
                        || self.filters.halloween_only;
                    let matching = self
                        .plan
                        .as_ref()
                        .map(|p| p.items.iter().filter(|i| self.filters.matches(i)).count())
                        .unwrap_or(0);
                    let select_label = if filtered {
                        format!("Select matching ({matching})")
                    } else {
                        format!("Select all ({matching})")
                    };
                    if ui.button(select_label).clicked() {
                        if let (Some(e), Some(_)) = (&mut self.editor, &self.plan) {
                            let f = self.filters.clone();
                            e.select_where(|i| f.matches(i));
                            self.message = format!("{} selected", e.selection.len());
                        }
                    }
                    if ui.button("Clear").clicked() {
                        if let Some(e) = &mut self.editor {
                            e.clear_selection();
                        }
                    }
                });

                ui.add_space(3.0);
                ui.horizontal_wrapped(|ui| {
                    let has_sel = self
                        .editor
                        .as_ref()
                        .map(|e| !e.selection.is_empty())
                        .unwrap_or(false);
                    ui.label(egui::RichText::new("MOVE SELECTION").size(11.0).weak());
                    let total_pages = self
                        .plan
                        .as_ref()
                        .map(|p| p.slots.div_ceil(50))
                        .unwrap_or(80)
                        .max(1);
                    ui.add_enabled(
                        has_sel,
                        egui::DragValue::new(&mut self.dest_page).range(1..=total_pages).speed(0.1),
                    );
                    if ui
                        .add_enabled(has_sel, egui::Button::new("TO PAGE"))
                        .on_hover_ui(|ui| paint_text(ui, "MOVE THE SELECTED ITEMS TO THE PAGE IN THE BOX ON THE LEFT", 11.0, egui::Color32::from_rgb(235, 226, 202), 300.0))
                        .clicked()
                    {
                        if let Some(e) = &mut self.editor {
                            let p = self.dest_page;
                            e.move_selection_to_page(p);
                            self.message = format!("moved {} item(s) to page {p}", e.selection.len());
                            self.page_plan = p;
                        }
                    }
                    if ui
                        .add_enabled(!has_sel, egui::Button::new("COMPACT BAG"))
                        .on_hover_ui(|ui| paint_text(ui, "PULL EVERY ITEM FORWARD SO THERE ARE NO GAPS", 11.0, egui::Color32::from_rgb(235, 226, 202), 300.0))
                        .clicked()
                    {
                        if let Some(e) = &mut self.editor {
                            let n = e.compact();
                            self.message = format!("compacted {n} item(s) to the front");
                        }
                    }
                    ui.separator();
                    let sort_all = !has_sel;
                    if ui
                        .button(if sort_all { "Sort all class > slot > name" } else { "Sort class > slot > name" })
                        .on_hover_text(egui::RichText::new(if sort_all {
                            "sort the whole bag (nothing selected)"
                        } else {
                            "sort the selection in place"
                        }).size(11.0))
                        .clicked()
                    {
                        if let Some(e) = &mut self.editor {
                            if sort_all {
                                e.sort_all(&[SortKey::ClassSlotName], self.sort_desc);
                            } else {
                                e.sort_selection(&[SortKey::ClassSlotName], self.sort_desc);
                            }
                        }
                    }
                    if ui.button("Sort name").clicked() {
                        if let Some(e) = &mut self.editor {
                            if sort_all {
                                e.sort_all(&[SortKey::Name], self.sort_desc);
                            } else {
                                e.sort_selection(&[SortKey::Name], self.sort_desc);
                            }
                        }
                    }
                    // The game's five sort controls, mapped to the local keys. Type uses
                    // defindex because it groups the same item type together.
                    for (label, key) in [
                        ("Rarity", SortKey::Quality),
                        ("Type", SortKey::Defindex),
                        ("Class", SortKey::ClassSlotName),
                        ("Slot", SortKey::Slot),
                        ("Date", SortKey::Date),
                    ] {
                        if ui.button(label).clicked() {
                            if let Some(e) = &mut self.editor {
                                if sort_all {
                                    e.sort_all(&[key], self.sort_desc);
                                } else {
                                    e.sort_selection(&[key], self.sort_desc);
                                }
                            }
                        }
                    }
                    // sort direction. It used to say "desc", which reads as "description" -
                    // descriptions come from the item tooltip, this only flips the sort order.
                    labelled_check(ui, &mut self.sort_desc, "DESCENDING").on_hover_ui(|ui| {
                        paint_text(
                            ui,
                            "SORT DIRECTION: HIGHEST/LAST FIRST. APPLIES TO BOTH SORT BUTTONS",
                            11.0,
                            egui::Color32::from_rgb(235, 226, 202),
                            300.0,
                        );
                    });
                    ui.separator();
                    if ui
                        .button("Dedupe uniques")
                        .on_hover_ui(|ui| paint_text(ui, "ONE COPY OF EACH DISTINCT UNIQUE WEAPON AT THE END; CRAFTABLE+TRADEABLE DUPLICATES TO THE FRONT", 11.0, egui::Color32::from_rgb(235, 226, 202), 340.0))
                        .clicked()
                    {
                        if let Some(e) = &mut self.editor {
                            let r = e.dedupe_unique_weapons();
                            self.message = format!(
                                "collection {} - dupes {} - ineligible {}",
                                r.collection, r.duplicates_moved, r.ineligible_duplicates
                            );
                        }
                    }
                });

                ui.add_space(3.0);
                ui.horizontal(|ui| {
                    let dirty = self.editor.as_ref().map(|e| e.is_dirty()).unwrap_or(false);
                    let changes = self.editor.as_ref().map(|e| e.change_count()).unwrap_or(0);

                    let missing = self.editor.as_ref().map(|e| e.unplaced().len()).unwrap_or(0);
                    // Status first, then the button: the button stays visible even when the
                    // plan is incomplete, it is just disabled with the reason on hover.
                    if self.applying {
                        ui.label(
                            egui::RichText::new("APPLYING... STEAM IS MOVING THE ITEMS")
                                .size(11.0)
                                .color(egui::Color32::from_rgb(207, 106, 50)),
                        );
                        ui.spinner();
                    } else if missing > 0 {
                        ui.label(
                            egui::RichText::new(format!("{missing} ITEM(S) NOT IN THE PLAN"))
                                .size(11.0)
                                .color(egui::Color32::from_rgb(255, 205, 90)),
                        );
                    } else if !dirty {
                        ui.label(egui::RichText::new("PLANNED INVENTORY MATCHES THE LIVE BACKPACK").size(11.0).weak());
                    }

                    if !self.applying && !self.confirming {
                        let can_apply = dirty && missing == 0;
                        let b = egui::Button::new(
                            egui::RichText::new(format!("APPLY {changes} CHANGES")).strong(),
                        )
                        .min_size(egui::vec2(170.0, 26.0));
                        let resp = ui.add_enabled(can_apply, b).on_disabled_hover_ui(|ui| {
                            paint_text(
                                ui,
                                if missing > 0 {
                                    "DRAG EVERY ITEM INTO THE PLAN FIRST, OR UNTICK EMPTY - APPLY WOULD HAVE NOWHERE TO PUT THE REST"
                                } else {
                                    "NOTHING TO APPLY: THE PLAN MATCHES THE LIVE BACKPACK"
                                },
                                11.0,
                                egui::Color32::from_rgb(235, 226, 202),
                                320.0,
                            );
                        });
                        if resp.clicked() {
                            self.confirming = true;
                        }
                        if ui.button("Cancel").clicked() {
                            if let (Some(e), Some(p)) = (&mut self.editor, &self.plan) {
                                e.reset(p);
                                self.message = "reverted to live backpack".into();
                            }
                        }
                    } else if !self.applying {
                        ui.label(
                            egui::RichText::new(format!(
                                "Apply {changes} position changes? A backup is written first."
                            ))
                            .size(11.0),
                        );
                        if ui.button(egui::RichText::new("Yes, apply").strong()).clicked() {
                            let desired = self.editor.as_ref().map(|e| e.desired());
                            let sent = match desired {
                                Some(desired) => {
                                    self.mark_command_sent();
                                    self.tx.send(Command::Apply(desired)).is_ok()
                                }
                                None => false,
                            };
                            self.confirming = false;
                            self.applying = sent;
                            // demo has no worker: say so instead of spinning forever on
                            // "applying...", which looked like the app had hung
                            self.log = if sent {
                                "applying... (Steam is moving the items, this can take a minute)".into()
                            } else {
                                "demo mode: there is no GC worker, so nothing was sent".into()
                            };
                        }
                        if ui.button("Cancel").clicked() {
                            self.confirming = false;
                        }
                    }

                    // everything right-aligned lives in ONE container at the end, or it
                    // swallows the space the APPLY button needs
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let can_redo = self.editor.as_ref().map(|e| e.can_redo()).unwrap_or(false);
                        let can_undo = self.editor.as_ref().map(|e| e.can_undo()).unwrap_or(false);
                        if arrow_button(ui, true, can_redo, "REDO - CTRL+Y (OR CTRL+R)").clicked() {
                            if let Some(e) = &mut self.editor {
                                if e.redo() {
                                    self.message = "REDO".into();
                                }
                            }
                        }
                        if arrow_button(ui, false, can_undo, "UNDO - CTRL+Z").clicked() {
                            if let Some(e) = &mut self.editor {
                                if e.undo() {
                                    self.message = "UNDO".into();
                                }
                            }
                        }
                        ui.add_space(4.0);
                        ui.label(
                            egui::RichText::new(&self.log)
                                .size(11.0)
                                .color(egui::Color32::from_rgb(207, 106, 50)),
                        );
                    });
                });
            });

        if let Some(err) = self.error.clone() {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.colored_label(egui::Color32::from_rgb(220, 90, 90), err);
            });
            return;
        }

        let Some(plan) = self.plan.clone() else {
            egui::CentralPanel::default().show(ctx, |ui| {
                // painted, so it uses the backpack font and the same orange as the status line
                ui.centered_and_justified(|ui| {
                    ui.label(
                        egui::RichText::new("LOADING BACKPACK...")
                            .size(15.0)
                            .color(egui::Color32::from_rgb(207, 106, 50)),
                    );
                });
            });
            return;
        };

        // gather icon requests for both visible pages
        let mut wanted: Vec<(u64, crate::icons::IconSource)> = Vec::new();
        for it in &plan.items {
            if let Some((key, source)) = App::icon_key(&self.store, it) {
                wanted.push((key, source));
            }
            // custom decals (Conscientious Objector, Flair!) live in Steam UGC and need a
            // Web API key to resolve; without one the cell still gets a decal marker
            if let Some(decal) = it.decal {
                wanted.push((
                    dkey(decal),
                    crate::icons::IconSource::Ugc {
                        ids: decal_ids(it),
                        api_key: self.api_key(),
                    },
                ));
            }
        }
        self.want_icons(wanted);

        // ---------- one big backpack, CURRENT / PLANNED as tabs
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(egui::Color32::from_rgb(40, 37, 36)).inner_margin(10.0))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if gear_button(ui, self.show_settings).clicked() {
                        self.show_settings = !self.show_settings;
                    }
                    ui.add_space(6.0);
                    if tab_button(ui, "ACTIONS", self.show_actions) {
                        self.show_actions = !self.show_actions;
                    }
                    // the CURRENT / PLANNED tabs are meaningless side by side - both bags are
                    // on screen - so they only exist in tabs mode
                    if self.settings.layout == crate::settings::LayoutMode::Tabs {
                        ui.add_space(6.0);
                        if tab_button(ui, "CURRENT", self.tab == Tab::Current) {
                            self.tab = Tab::Current;
                        }
                        if tab_button(ui, "PLANNED", self.tab == Tab::Planned) {
                            self.tab = Tab::Planned;
                        }
                        ui.add_space(10.0);
                        let hint = match self.tab {
                            Tab::Current => "LIVE FROM STEAM - READ ONLY",
                            Tab::Planned => "EDITABLE - NOTHING SENT UNTIL APPLY",
                        };
                        ui.label(egui::RichText::new(hint).size(11.0).weak());
                        if self.tab == Tab::Planned {
                            ui.add_space(12.0);
                            self.clear_plan_button(ui);
                        }
                    }
                });
                ui.add_space(6.0);
                match self.settings.layout {
                    crate::settings::LayoutMode::SideBySide => {
                        // Both bags at once, each pinned to an exact half. `ui.columns` lets a
                        // wide grid grow past its share, which pushed the planned bag off the
                        // right edge of the window.
                        let area = ui.available_rect_before_wrap();
                        let gap = 10.0;
                        let half = ((area.width() - gap * 3.0) * 0.5).max(200.0);
                        let left = egui::Rect::from_min_size(
                            egui::pos2(area.left() + gap, area.top()),
                            egui::vec2(half, area.height()),
                        );
                        let right = egui::Rect::from_min_size(
                            egui::pos2(area.left() + gap * 2.0 + half, area.top()),
                            egui::vec2(half, area.height()),
                        );
                        ui.scope_builder(egui::UiBuilder::new().max_rect(left), |ui| {
                            // fixed-height header rows: the EMPTY checkbox on the right is
                            // taller than a plain label, which pushed the planned grid down
                            // a few points and broke the alignment
                            ui.allocate_ui_with_layout(
                                egui::vec2(half, 18.0),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        egui::RichText::new("CURRENT - LIVE FROM STEAM, READ ONLY")
                                            .size(11.0)
                                            .color(egui::Color32::from_rgb(170, 161, 137)),
                                    );
                                },
                            );
                            self.backpack(ui, &plan, false, Some(half));
                        });
                        ui.scope_builder(egui::UiBuilder::new().max_rect(right), |ui| {
                            ui.allocate_ui_with_layout(
                                egui::vec2(half, 18.0),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        egui::RichText::new(
                                            "PLANNED - EDITABLE, NOTHING SENT UNTIL APPLY",
                                        )
                                        .size(11.0)
                                        .color(egui::Color32::from_rgb(170, 161, 137)),
                                    );
                                    ui.add_space(10.0);
                                    // CLEAR PLAN enters this mode; give the user the toggle
                                    // the Apply hint refers to instead of a dead end.
                                    let mut empty = self
                                        .editor
                                        .as_ref()
                                        .map(|e| e.empty_plan)
                                        .unwrap_or(false);
                                    labelled_check(ui, &mut empty, "EMPTY");
                                    if let Some(e) = &mut self.editor {
                                        if empty != e.empty_plan {
                                            e.set_empty_plan(empty);
                                        }
                                    }
                                    self.clear_plan_button(ui);
                                },
                            );
                            self.backpack(ui, &plan, true, Some(half));
                        });
                        // hairline between the two bags
                        let x = area.left() + gap * 1.5 + half;
                        ui.painter_at(area).line_segment(
                            [
                                egui::pos2(x, area.top() + 4.0),
                                egui::pos2(x, area.bottom() - 4.0),
                            ],
                            egui::Stroke::new(1.0, egui::Color32::from_rgb(78, 72, 66)),
                        );
                    }
                    crate::settings::LayoutMode::Tabs => {
                        let editable = self.tab == Tab::Planned;
                        self.backpack(ui, &plan, editable, None);
                    }
                }

                // A release that no cell and no page button consumed cancels the drag. This
                // has to happen ONCE per frame, after both panels have drawn: running it at
                // the end of backpack() meant the left panel cleared `dragging` before the
                // right panel could accept the drop.
                if ui.input(|i| i.pointer.any_released()) {
                    if let Some(e) = &mut self.editor {
                        e.dragging = None;
                        e.drag_from_plan = false;
                    }
                    self.page_hover = None;
                }
            });

        if self.show_settings {
            self.settings_window(ctx, settings_was_open);
        }
        self.draw_actions_window(ctx);
    }
}


fn field(ui: &mut egui::Ui, label: &str, value: &mut String, hint: &str) {
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new(label).size(11.0));
        ui.add(
            egui::TextEdit::singleline(value)
                .hint_text(hint)
                .desired_width(300.0)
                .font(egui::TextStyle::Monospace),
        );
    });
}

fn parse_field(text: &str, label: &str) -> Result<u64, String> {
    let s = text.trim();
    if s.is_empty() {
        return Err(format!("{label} is required"));
    }
    s.parse::<u64>()
        .map_err(|_| format!("{label} must be a numeric item ID"))
}

fn parse_u32_field(text: &str, label: &str) -> Result<u32, String> {
    let s = text.trim();
    if s.is_empty() {
        return Err(format!("{label} is required"));
    }
    s.parse::<u32>()
        .map_err(|_| format!("{label} must be a number from 0 to 4294967295"))
}

fn parse_list(text: &str) -> Result<Vec<u64>, String> {
    let mut out = Vec::new();
    for part in text.split(',') {
        let s = part.trim();
        if s.is_empty() {
            continue;
        }
        out.push(s.parse::<u64>().map_err(|_| format!("invalid item ID {s:?}"))?);
    }
    if out.is_empty() {
        Err("at least one item ID is required".into())
    } else {
        Ok(out)
    }
}

/// TF2-style cog: eight spokes around a ring, drawn rather than typed so it cannot fall
/// back to a missing-glyph box like the W did.
fn gear_button(ui: &mut egui::Ui, active: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(22.0, 22.0), egui::Sense::click());
    let col = if active {
        egui::Color32::from_rgb(207, 106, 50)
    } else if resp.hovered() {
        egui::Color32::from_rgb(235, 226, 202)
    } else {
        egui::Color32::from_rgb(170, 161, 137)
    };
    let c = rect.center();
    let p = ui.painter();
    for i in 0..8 {
        let a = i as f32 * std::f32::consts::TAU / 8.0;
        let dir = egui::vec2(a.cos(), a.sin());
        p.line_segment(
            [c + dir * 6.0, c + dir * 9.5],
            egui::Stroke::new(2.5, col),
        );
    }
    p.circle_stroke(c, 5.5, egui::Stroke::new(2.0, col));
    p.circle_filled(c, 1.8, col);
    resp.on_hover_text(
        egui::RichText::new("SETTINGS: LAYOUT, HOUSEKEEPING").size(11.0),
    )
}



/// Decal textures share the icon map, under a key that cannot collide with item icons.
const DECAL_KEY: u64 = 1 << 63;
fn dkey(id: u64) -> u64 {
    DECAL_KEY | (id & !DECAL_KEY)
}

/// The two attribute halves can be combined either way round; the loader tries both.
fn decal_ids(it: &crate::pipeline::ItemView) -> Vec<u64> {
    let mut ids = Vec::new();
    if let Some(id) = it.decal {
        ids.push(id);
        let swapped = id.rotate_right(32);
        if swapped != id {
            ids.push(swapped);
        }
    }
    ids
}

/// A Steam Web API key, from the environment or a local file. Only used to resolve decal
/// UGC ids; nothing else in the app needs it.
pub fn steam_api_key() -> Option<String> {
    if let Ok(k) = std::env::var("STEAM_WEB_API_KEY") {
        if !k.trim().is_empty() {
            return Some(k.trim().to_string());
        }
    }
    std::fs::read_to_string("cache/steam_web_api_key.txt")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Draw wrapped text through the painter instead of through a widget.
///
/// Widget text (`Checkbox` labels, `on_hover_text`, `SelectableLabel`) is laid out with a
/// text style, and for wide glyphs the resulting quad does not match the atlas entry it
/// samples - the W comes out as a dense hatch. `Painter::text` is the path the backpack
/// labels already use, and it renders the same glyph correctly.
fn paint_text(ui: &mut egui::Ui, text: &str, size: f32, colour: egui::Color32, wrap: f32) {
    let font = egui::FontId::proportional(size);
    let galley = ui
        .painter()
        .layout(text.to_owned(), font, colour, wrap);
    let (rect, _) = ui.allocate_exact_size(galley.size(), egui::Sense::hover());
    ui.painter().galley(rect.min, galley, colour);
}



/// Chunky TF2-style arrow for undo / redo.
fn arrow_button(ui: &mut egui::Ui, right: bool, enabled: bool, tip: &str) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(22.0, 20.0), egui::Sense::click());
    let col = if !enabled {
        egui::Color32::from_rgb(92, 86, 78)
    } else if resp.hovered() {
        egui::Color32::from_rgb(240, 150, 80)
    } else {
        // TF2's accent orange, the same as the tick boxes
        egui::Color32::from_rgb(207, 106, 50)
    };
    let c = rect.center();
    let d = if right { 1.0 } else { -1.0 };
    let p = ui.painter();
    // chevron
    p.line_segment(
        [egui::pos2(c.x - d * 3.0, c.y - 6.0), egui::pos2(c.x + d * 3.5, c.y)],
        egui::Stroke::new(2.5, col),
    );
    p.line_segment(
        [egui::pos2(c.x + d * 3.5, c.y), egui::pos2(c.x - d * 3.0, c.y + 6.0)],
        egui::Stroke::new(2.5, col),
    );
    // tail
    p.line_segment(
        [egui::pos2(c.x - d * 7.0, c.y), egui::pos2(c.x + d * 1.5, c.y)],
        egui::Stroke::new(2.5, col),
    );
    // painted tooltip: widget text mangles wide glyphs in this font
    resp.on_hover_ui(|ui| {
        paint_text(
            ui,
            tip,
            11.0,
            egui::Color32::from_rgb(235, 226, 202),
            240.0,
        );
    })
}

/// TF2-style radio: painted ring + label, no widget text involved.
fn labelled_radio<T: PartialEq + Copy>(
    ui: &mut egui::Ui,
    current: &mut T,
    value: T,
    label: &str,
) -> egui::Response {
    let text_colour = egui::Color32::from_rgb(220, 212, 190);
    let d = 14.0;
    let gap = 6.0;
    let font = egui::FontId::proportional(12.0);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, text_colour);
    let size = egui::vec2(d + gap + galley.size().x, galley.size().y.max(d));
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
    let selected = *current == value;
    let col = if selected {
        egui::Color32::from_rgb(207, 106, 50)
    } else if resp.hovered() {
        egui::Color32::from_rgb(235, 226, 202)
    } else {
        egui::Color32::from_rgb(170, 161, 137)
    };
    let c = egui::pos2(rect.left() + d * 0.5, rect.center().y);
    let p = ui.painter();
    p.circle_stroke(c, d * 0.5 - 1.0, egui::Stroke::new(1.5, col));
    if selected {
        p.circle_filled(c, d * 0.5 - 4.0, col);
    }
    p.galley(
        egui::pos2(rect.left() + d + gap, rect.center().y - galley.size().y * 0.5),
        galley,
        text_colour,
    );
    if resp.clicked() {
        *current = value;
    }
    resp
}

/// TF2-style checkbox: painted box, tick and label - none of it through widget text.
fn labelled_check(ui: &mut egui::Ui, value: &mut bool, label: &str) -> egui::Response {
    let text_colour = egui::Color32::from_rgb(220, 212, 190);
    let box_w = 14.0;
    let gap = 6.0;
    let font = egui::FontId::proportional(12.0);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font.clone(), text_colour);
    let size = egui::vec2(box_w + gap + galley.size().x, galley.size().y.max(box_w));
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
    let col = if resp.hovered() {
        egui::Color32::from_rgb(235, 226, 202)
    } else {
        egui::Color32::from_rgb(170, 161, 137)
    };
    let b = egui::Rect::from_min_size(
        egui::pos2(rect.left(), rect.center().y - box_w * 0.5),
        egui::vec2(box_w, box_w),
    );
    let p = ui.painter();
    p.rect_filled(b, 2.0, egui::Color32::from_rgb(30, 27, 25));
    p.rect_stroke(
        b,
        2.0,
        egui::Stroke::new(1.0, col),
        egui::StrokeKind::Inside,
    );
    if *value {
        let c = b.center();
        let tick = egui::Color32::from_rgb(207, 106, 50);
        p.line_segment(
            [egui::pos2(c.x - 4.0, c.y + 0.5), egui::pos2(c.x - 1.5, c.y + 3.5)],
            egui::Stroke::new(2.0, tick),
        );
        p.line_segment(
            [egui::pos2(c.x - 1.5, c.y + 3.5), egui::pos2(c.x + 4.5, c.y - 3.5)],
            egui::Stroke::new(2.0, tick),
        );
    }
    p.galley(
        egui::pos2(b.right() + gap, rect.center().y - galley.size().y * 0.5),
        galley,
        text_colour,
    );
    if resp.clicked() {
        *value = !*value;
    }
    resp
}

impl App {

    /// CLEAR PLAN: an action, not a mode - every click blanks the planned bag again so you
    /// can start over. Undo (ctrl+z) brings the previous layout straight back.
    fn clear_plan_button(&mut self, ui: &mut egui::Ui) {
        if ui
            .add(egui::Button::new(egui::RichText::new("CLEAR PLAN").size(11.0)))
            .on_hover_ui(|ui| {
                paint_text(
                    ui,
                    "EMPTY THE PLANNED BAG SO ITEMS CAN BE DRAGGED ACROSS FROM CURRENT. CTRL+Z UNDOES IT",
                    11.0,
                    egui::Color32::from_rgb(235, 226, 202),
                    320.0,
                );
            })
            .clicked()
        {
            if let Some(e) = &mut self.editor {
                e.clear_plan();
            }
            self.message = "PLANNED BAG CLEARED - DRAG ITEMS ACROSS FROM CURRENT".into();
        }
    }

    // ------------------------------------------------------- GC item actions UI

    fn draw_actions_window(&mut self, ctx: &egui::Context) {
        if !self.show_actions {
            return;
        }
        let mut open = true;
        egui::Window::new("GC ITEM ACTIONS")
            .open(&mut open)
            .default_size(egui::vec2(650.0, 660.0))
            .min_size(egui::vec2(430.0, 400.0))
            .vscroll(true)
            .show(ctx, |ui| {
                ui.label(
                    egui::RichText::new("ITEM ACTIONS - LOCAL STEAM GC, NO CREDENTIALS")
                        .strong(),
                );
                ui.label(
                    egui::RichText::new(
                        "Nothing is sent until you confirm. Most item actions are irreversible; every result is checked against a fresh backpack refresh.",
                    )
                    .size(11.0)
                    .color(egui::Color32::from_rgb(255, 205, 90)),
                );
                ui.separator();

                if self.action_busy {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("waiting for the GC and verifying the result...");
                    });
                }

                let pending = self.pending_action.clone();
                if self.pending_auto || pending.is_some() {
                    self.actions_confirm(ui, pending.as_ref());
                } else {
                    self.actions_form(ui);
                }

                ui.separator();
                ui.collapsing("LAST RESULT", |ui| {
                    if let Some(r) = &self.action_report {
                        ui.label(r.format());
                        ui.label(egui::RichText::new(r.evidence()).size(11.0).weak());
                    } else {
                        ui.label("no action has run yet");
                    }
                });
                ui.collapsing(format!("HISTORY ({})", self.action_log.len()), |ui| {
                    for line in &self.action_log {
                        ui.label(line);
                        ui.separator();
                    }
                });
            });
        self.show_actions = open;
    }

    fn actions_form(&mut self, ui: &mut egui::Ui) {
        ui.heading("FROM YOUR BACKPACK");
        let usable = self.plan.as_ref().map(act::usable_items).unwrap_or_default();
        if usable.is_empty() {
            ui.label(
                egui::RichText::new("No obvious consumables found. Use the manual form below.")
                    .size(11.0)
                    .weak(),
            );
        }
        for u in &usable {
            ui.horizontal_wrapped(|ui| {
                ui.label(&u.name);
                for s in &u.suggestions {
                    if ui.small_button(s.label()).clicked() {
                        self.apply_suggestion(u, *s);
                    }
                }
            });
        }

        ui.separator();
        ui.heading("MANUAL ACTION");
        egui::ComboBox::from_label("ACTION")
            .selected_text(self.form_action.label())
            .show_ui(ui, |ui| {
                for kind in ActionKind::ALL {
                    // The raw packet form stays behind its own toggle: it can send
                    // literally anything, so it must not be one click away.
                    if *kind == ActionKind::Raw && !self.raw_enabled {
                        continue;
                    }
                    ui.selectable_value(&mut self.form_action, *kind, kind.label());
                }
            });

        field(ui, "ITEM ID", &mut self.form_item, "target item (or the item to use)");
        field(ui, "TOOL ID", &mut self.form_tool, "key / wrap / nametag / paint / part / xifier");
        field(ui, "ITEM IDS", &mut self.form_ids, "comma-separated, for craft / trade-up");
        field(ui, "EXTRA", &mut self.form_extra, "recipe, style, sort type or Steam ID");
        if self.form_action == ActionKind::Name || self.form_action == ActionKind::Describe {
            let limit = if self.form_action == ActionKind::Name {
                40
            } else {
                80
            };
            let used = self.form_name.trim().chars().count();
            field(
                ui,
                if limit == 40 { "NAME" } else { "DESCRIPTION" },
                &mut self.form_name,
                if limit == 40 {
                    "the new custom name"
                } else {
                    "the new custom description"
                },
            );
            ui.label(
                egui::RichText::new(format!("{used}/{limit} characters (the game's limit)"))
                    .size(11.0)
                    .color(if used > limit {
                        egui::Color32::from_rgb(220, 80, 80)
                    } else {
                        egui::Color32::from_rgb(150, 142, 122)
                    }),
            );
        }
        if self.form_action == ActionKind::RemoveAttribute {
            egui::ComboBox::from_label("ATTRIBUTE")
                .selected_text(self.form_attribute.label())
                .show_ui(ui, |ui| {
                    for a in act::RemovableAttribute::ALL {
                        ui.selectable_value(&mut self.form_attribute, *a, a.label());
                    }
                });
        }

        let was_raw = self.raw_enabled;
        ui.checkbox(&mut self.raw_enabled, "SHOW RAW PACKET FORM (EXPERT)");
        if was_raw && !self.raw_enabled && self.form_action == ActionKind::Raw {
            self.form_action = ActionKind::Use;
        }
        if self.raw_enabled {
            field(ui, "MSG ID", &mut self.raw_msg_type, "decimal or 0x hex");
            field(
                ui,
                "BODY HEX",
                &mut self.raw_hex,
                "legacy struct body only (the 18-byte header is added) or protobuf body",
            );
            ui.checkbox(&mut self.raw_protobuf, "protobuf framed (otherwise legacy)");
        }

        if ui.button("PREPARE ACTION").clicked() {
            match self.build_action() {
                Ok(action) => {
                    self.pending_action = Some(action);
                    self.form_error.clear();
                }
                Err(e) => self.form_error = e,
            }
        }
        if !self.form_error.is_empty() {
            ui.colored_label(egui::Color32::from_rgb(255, 110, 110), &self.form_error);
        }

        ui.separator();
        ui.heading("CRAFTING");
        let sel = self.selected_ids();
        ui.label(
            egui::RichText::new(format!(
                "{} item(s) selected in the backpack (click items to select)",
                sel.len()
            ))
            .size(11.0)
            .weak(),
        );
        ui.horizontal_wrapped(|ui| {
            let presets = [
                ("SMELT 2 weapons -> Scrap", crate::crafting::RECIPE_SCRAP, 2usize),
                ("COMBINE 3 Scrap -> Reclaimed", crate::crafting::RECIPE_RECLAIMED, 3),
                ("COMBINE 3 Reclaimed -> Refined", crate::crafting::RECIPE_REFINED, 3),
                ("HAT: 3 Refined", crate::crafting::RECIPE_HAT, 3),
                ("CLASS HAT: 4 Refined + token", crate::crafting::RECIPE_HAT_TOKEN, 5),
            ];
            for (label, recipe, needed) in presets {
                if ui.button(label).clicked() {
                    if sel.len() == needed {
                        self.pending_action = Some(act::Action::Craft {
                            items: sel.clone(),
                            recipe,
                        });
                        self.form_error.clear();
                    } else {
                        self.form_error = format!("select exactly {needed} items first");
                    }
                }
            }
        });
        if ui.button("AUTO REFINED (all craftable weapons)").clicked() {
            self.pending_auto = true;
            self.form_error.clear();
        }
        ui.label(
            egui::RichText::new(
                "Auto pairs same-class weapons into Scrap, then upgrades 3:1 to Reclaimed and Refined. It consumes the selected items; confirmation shows the plan first.",
            )
            .size(11.0)
            .weak(),
        );
    }

    fn actions_confirm(&mut self, ui: &mut egui::Ui, pending: Option<&act::Action>) {
        if pending.is_none() && self.pending_auto {
            let lines: Vec<String> = self
                .plan
                .as_ref()
                .map(crate::crafting::preview)
                .unwrap_or_default();
            ui.heading("CONFIRM: AUTO REFINE METAL");
            for line in lines {
                ui.label(line);
            }
            ui.label(
                egui::RichText::new(
                    "This consumes craftable weapons and metal in several irreversible steps. Each tier is verified against a fresh backpack refresh.",
                )
                .size(11.0)
                .color(egui::Color32::from_rgb(255, 120, 90)),
            );
            ui.horizontal(|ui| {
                if !self.action_busy
                    && ui
                        .button(egui::RichText::new("YES, AUTO CRAFT").strong())
                        .clicked()
                {
                    self.mark_command_sent();
                    if self.tx.send(Command::AutoCraft).is_ok() {
                        self.action_busy = true;
                        self.pending_auto = false;
                        self.log = "crafting metal...".into();
                    } else {
                        self.form_error = "no GC worker (demo mode: nothing was sent)".into();
                    }
                }
                if ui.button("CANCEL").clicked() {
                    self.pending_auto = false;
                }
            });
            return;
        }
        let Some(pending) = pending else { return };
        let names = self.plan.as_ref().map(act::name_map).unwrap_or_default();
        ui.heading(format!("CONFIRM: {}", pending.verb()));
        ui.label(pending.describe(&names));
        ui.label(
            egui::RichText::new(pending.consequence())
                .size(11.0)
                .color(egui::Color32::from_rgb(255, 120, 90)),
        );
        let encoded = crate::wire::encode_action(pending);
        match &encoded {
            Ok((msg_type, payload)) => {
                ui.label(
                    egui::RichText::new(format!(
                        "GC message 0x{msg_type:08X} ({} bytes)",
                        payload.len()
                    ))
                    .monospace()
                    .size(11.0),
                );
                ui.label(
                    egui::RichText::new(hex::encode(&payload[..payload.len().min(48)]))
                        .monospace()
                        .size(10.0)
                        .weak(),
                );
            }
            Err(e) => {
                ui.colored_label(egui::Color32::from_rgb(255, 110, 110), e.to_string());
            }
        }
        ui.horizontal(|ui| {
            // Never offer to send a packet we just failed to build.
            let can_send = encoded.is_ok() && !self.action_busy;
            if ui
                .add_enabled(
                    can_send,
                    egui::Button::new(egui::RichText::new("YES, SEND TO THE GC").strong()),
                )
                .clicked()
            {
                self.mark_command_sent();
                if self.tx.send(Command::DoAction((*pending).clone())).is_ok() {
                    self.action_busy = true;
                    self.pending_action = None;
                    self.log = "sending item action to the GC...".into();
                } else {
                    self.form_error = "no GC worker (demo mode: nothing was sent)".into();
                }
            }
            if ui.button("CANCEL").clicked() {
                self.pending_action = None;
            }
        });
    }

    fn apply_suggestion(&mut self, item: &act::UsableItem, suggestion: act::Suggestion) {
        match suggestion {
            act::Suggestion::Use => {
                self.pending_action = Some(act::Action::UseItem { item: item.id });
            }
            act::Suggestion::UnwrapGift => {
                self.pending_action = Some(act::Action::UnwrapGift { gift: item.id });
            }
            act::Suggestion::Unbox => {
                self.form_action = ActionKind::Unbox;
                self.form_item = item.id.to_string();
                let key = self
                    .plan
                    .as_ref()
                    .and_then(|p| {
                        act::usable_items(p)
                            .into_iter()
                            .find(|u| u.suggestions.contains(&act::Suggestion::Key))
                    })
                    .map(|u| u.id)
                    .unwrap_or(0);
                self.form_tool = if key == 0 {
                    String::new()
                } else {
                    key.to_string()
                };
                self.form_error = "set the key ID (0 = keyless case), then PREPARE".into();
            }
            act::Suggestion::GiftWrap => {
                self.form_action = ActionKind::Wrap;
                self.form_tool = item.id.to_string();
                self.form_error = "set the ITEM ID to wrap, then PREPARE".into();
            }
            act::Suggestion::DeliverGift => {
                self.form_action = ActionKind::Deliver;
                self.form_item = item.id.to_string();
                self.form_error = "set the recipient Steam ID in EXTRA, then PREPARE".into();
            }
            act::Suggestion::Name => {
                self.pending_tool = Some(PendingTool::Name(item.id, false));
                self.message = format!("Name tag armed: click the item to name with {}", item.name);
            }
            act::Suggestion::Description => {
                self.pending_tool = Some(PendingTool::Name(item.id, true));
                self.message = format!(
                    "Description tag armed: click the item to describe with {}",
                    item.name
                );
            }
            act::Suggestion::Paint => {
                self.pending_tool = Some(PendingTool::Paint(item.id));
                self.message = format!("Paint can armed: click the item to paint with {}", item.name);
            }
            act::Suggestion::WarPaint => {
                // War paints are transformed into a weapon of a chosen definition; they
                // are not applied to a specific item in the backpack.
                self.form_action = ActionKind::WarPaint;
                self.form_tool = item.id.to_string();
                self.form_error =
                    "enter the weapon DEFINDEX to transform into, then PREPARE".into();
                self.show_actions = true;
            }
            act::Suggestion::StrangePart => {
                self.form_action = ActionKind::StrangePart;
                self.form_tool = item.id.to_string();
                self.form_error = "set the ITEM ID to apply the part to, then PREPARE".into();
            }
            act::Suggestion::Xifier => {
                self.form_action = ActionKind::Xifier;
                self.form_tool = item.id.to_string();
                self.form_error = "set the ITEM ID to apply the xifier to, then PREPARE".into();
            }
            act::Suggestion::Key => {
                self.form_action = ActionKind::Unbox;
                self.form_tool = item.id.to_string();
                self.form_error = "set the CASE item ID, then PREPARE".into();
            }
        }
    }

    fn build_action(&self) -> Result<act::Action, String> {
        let nonzero = |value: u64, label: &str| -> Result<u64, String> {
            if value == 0 {
                Err(format!("{label} must not be 0"))
            } else {
                Ok(value)
            }
        };
        let id = || nonzero(parse_field(&self.form_item, "ITEM ID")?, "ITEM ID");
        let tool = || nonzero(parse_field(&self.form_tool, "TOOL ID")?, "TOOL ID");
        let extra = || parse_field(&self.form_extra, "EXTRA");
        let ids = || -> Result<Vec<u64>, String> {
            let src = if self.form_ids.trim().is_empty() {
                &self.form_item
            } else {
                &self.form_ids
            };
            let list = parse_list(src)?;
            if list.contains(&0) {
                return Err("item ID list must not contain 0".into());
            }
            Ok(list)
        };
        Ok(match self.form_action {
            ActionKind::Use => act::Action::UseItem { item: id()? },
            ActionKind::Unbox => act::Action::UnlockCrate {
                // 0 is a valid keyless case: INVALID_ITEM_ID on the wire.
                key: self
                    .form_tool
                    .trim()
                    .parse::<u64>()
                    .map_err(|_| "TOOL ID must be numeric (0 = keyless)".to_string())?,
                item: id()?,
            },
            ActionKind::Craft => {
                let recipe: i16 = if self.form_extra.trim().is_empty() {
                    -2 // the GC's wildcard recipe, used when no recipe is given
                } else {
                    self.form_extra.trim().parse::<i16>().map_err(|_| {
                        "EXTRA recipe must be a number from -32768 to 32767".to_string()
                    })?
                };
                act::Action::Craft {
                    items: ids()?,
                    recipe,
                }
            }
            ActionKind::TradeUp => {
                let items = ids()?;
                if items.len() != 10 {
                    return Err("TRADE-UP needs exactly 10 item IDs in ITEM IDS".into());
                }
                act::Action::TradeUp { items }
            }
            ActionKind::Delete => act::Action::Delete { item: id()? },
            ActionKind::Wrap => act::Action::GiftWrap {
                wrap: tool()?,
                item: id()?,
            },
            ActionKind::Deliver => act::Action::DeliverGift {
                gift: id()?,
                steam_id: extra()?,
            },
            ActionKind::Unwrap => act::Action::UnwrapGift { gift: id()? },
            ActionKind::Name => {
                let name = self.form_name.trim();
                if name.is_empty() || name.contains('\0') {
                    return Err("NAME must be non-empty and contain no NUL bytes".into());
                }
                // Valve caps custom names at 40 characters (rename_tool_ui.cpp).
                if name.chars().count() > 40 {
                    return Err("NAME is longer than 40 characters (the game's limit)".into());
                }
                act::Action::NameItem {
                    nametag: tool()?,
                    item: id()?,
                    name: name.to_string(),
                    description: false,
                }
            }
            ActionKind::Describe => {
                let text = self.form_name.trim();
                if text.is_empty() || text.contains('\0') {
                    return Err("DESCRIPTION must be non-empty and contain no NUL bytes".into());
                }
                // Descriptions allow 80 characters in the game.
                if text.chars().count() > 80 {
                    return Err("DESCRIPTION is longer than 80 characters (the game's limit)".into());
                }
                act::Action::NameItem {
                    nametag: tool()?,
                    item: id()?,
                    name: text.to_string(),
                    description: true,
                }
            }
            ActionKind::RemoveName => act::Action::RemoveName { item: id()? },
            ActionKind::Paint => act::Action::Paint {
                paint: tool()?,
                item: id()?,
                pattern: 0,
            },
            ActionKind::RemoveAttribute => act::Action::RemoveAttribute {
                item: id()?,
                attribute: self.form_attribute,
            },
            ActionKind::Style => act::Action::SetStyle {
                item: id()?,
                style: parse_u32_field(&self.form_extra, "STYLE")?,
            },
            ActionKind::StrangePart => act::Action::ApplyStrangePart {
                part: tool()?,
                item: id()?,
            },
            ActionKind::RemoveStrangePart => act::Action::RemoveStrangePart {
                item: id()?,
                score_type: parse_u32_field(&self.form_extra, "SCORE TYPE")?,
            },
            ActionKind::ResetStrangeScores => act::Action::ResetStrangeScores { item: id()? },
            ActionKind::TransferStrangeCount => {
                let pair = parse_list(&self.form_extra)?;
                if pair.len() != 2 {
                    return Err("EXTRA needs exactly two IDs: source, destination".into());
                }
                act::Action::StrangeCountTransfer {
                    tool: tool()?,
                    src: pair[0],
                    dest: pair[1],
                }
            }
            ActionKind::Xifier => act::Action::ApplyXifier {
                xifier: tool()?,
                item: id()?,
            },
            ActionKind::UpgradeCard => act::Action::ApplyUpgradeCard {
                card: tool()?,
                item: id()?,
            },
            ActionKind::RemoveUpgradeCard => act::Action::RemoveUpgradeCard {
                item: id()?,
                attribute_index: parse_u32_field(&self.form_extra, "ATTRIBUTE INDEX")?,
            },
            ActionKind::Autograph => act::Action::ApplyAutograph {
                autograph: tool()?,
                item: id()?,
            },
            ActionKind::WarPaint => act::Action::ConsumePaintKit {
                source_id: tool()?,
                target_defindex: parse_u32_field(&self.form_extra, "TARGET DEFINDEX")?,
            },
            ActionKind::Sort => act::Action::Sort {
                sort_type: if self.form_extra.trim().is_empty() {
                    0
                } else {
                    parse_u32_field(&self.form_extra, "SORT TYPE")?
                },
            },
            ActionKind::Raw => {
                if !self.raw_enabled {
                    return Err("enable the EXPERT toggle before preparing a raw packet".into());
                }
                let msg_type = if let Some(hex) = self.raw_msg_type.trim().strip_prefix("0x") {
                    u32::from_str_radix(hex, 16)
                        .map_err(|_| "MSG ID hex is invalid".to_string())?
                } else {
                    parse_u32_field(&self.raw_msg_type, "MSG ID")?
                };
                act::Action::Raw {
                    msg_type,
                    protobuf: self.raw_protobuf,
                    hex: self.raw_hex.trim().to_string(),
                }
            }
        })
    }

    fn settings_window(&mut self, ctx: &egui::Context, was_open: bool) {
        let mut open = self.show_settings;
        let before = self.settings.layout;
        let before_key = self.settings.web_api_key.clone();
        let before_zoom = (self.settings.zoom, self.settings.auto_zoom, self.settings.sharp_text);
        let before_overflow = self.settings.overflow;
        let mut rect = None;
        let inner = egui::Window::new("SETTINGS")
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .show(ctx, |ui| {
                ui.set_width(320.0);
                ui.label(
                    egui::RichText::new("BACKPACK LAYOUT")
                        .size(11.0)
                        .color(egui::Color32::from_rgb(170, 161, 137)),
                );
                ui.add_space(4.0);
                labelled_radio(
                    ui,
                    &mut self.settings.layout,
                    crate::settings::LayoutMode::Tabs,
                    "TABS - ONE BAG AT A TIME (CURRENT / PLANNED)",
                );
                labelled_radio(
                    ui,
                    &mut self.settings.layout,
                    crate::settings::LayoutMode::SideBySide,
                    "SIDE BY SIDE - BOTH BAGS AT ONCE",
                );

                ui.add_space(10.0);
                ui.label(
                    egui::RichText::new("WHEN A MOVE DOES NOT FIT")
                        .size(11.0)
                        .color(egui::Color32::from_rgb(170, 161, 137)),
                );
                ui.add_space(4.0);
                labelled_radio(
                    ui,
                    &mut self.settings.overflow,
                    crate::settings::MoveOverflow::StayOnPage,
                    "SLIDE THE BLOCK LEFT - IT STAYS ON THE PAGE",
                );
                labelled_radio(
                    ui,
                    &mut self.settings.overflow,
                    crate::settings::MoveOverflow::Wrap,
                    "WRAP ONTO THE NEXT PAGE",
                );
                labelled_radio(
                    ui,
                    &mut self.settings.overflow,
                    crate::settings::MoveOverflow::Revert,
                    "REFUSE THE MOVE - LEAVE EVERYTHING WHERE IT WAS",
                );
                ui.add_space(10.0);
                ui.label(
                    egui::RichText::new("TEXT RENDERING")
                        .size(11.0)
                        .color(egui::Color32::from_rgb(170, 161, 137)),
                );
                ui.add_space(4.0);
                labelled_radio(
                    ui,
                    &mut self.settings.sharp_text,
                    false,
                    "SMOOTH - ANTIALIASED TEXT (DEFAULT)",
                );
                labelled_radio(
                    ui,
                    &mut self.settings.sharp_text,
                    true,
                    "SHARP - SOLID LETTERS, IN CASE THIN TEXT LOOKS STRIPED",
                );
                ui.add_space(8.0);
                ui.checkbox(
                    &mut self.settings.auto_zoom,
                    egui::RichText::new("FIT THE ZOOM TO THIS MACHINE AT STARTUP")
                        .size(11.0)
                        .color(egui::Color32::from_rgb(220, 212, 190)),
                );
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("UI ZOOM")
                            .size(11.0)
                            .color(egui::Color32::from_rgb(170, 161, 137)),
                    );
                    ui.add(
                        egui::Slider::new(&mut self.settings.zoom, 0.8..=1.6)
                            .step_by(0.05)
                            .fixed_decimals(2),
                    );
                });
                ui.add_space(10.0);
                paint_text(
                    ui,
                    "STEAM WEB API KEY (OPTIONAL)",
                    11.0,
                    egui::Color32::from_rgb(170, 161, 137),
                    320.0,
                );
                ui.add_space(3.0);
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.settings.web_api_key)
                            .hint_text("needed to show custom decal images")
                            .desired_width(258.0)
                            .font(egui::TextStyle::Monospace),
                    );
                    let save = egui::Button::new(egui::RichText::new("SAVE").size(11.0))
                        .min_size(egui::vec2(52.0, 18.0));
                    if ui.add(save).clicked() {
                        match crate::settings::save(&crate::settings::path(), &self.settings) {
                            Ok(()) => {
                                self.message = "STEAM WEB API KEY SAVED".into();
                                self.key_saved_at = ui.input(|i| i.time);
                            }
                            Err(err) => self.message = format!("could not save the key: {err}"),
                        }
                    }
                    let now = ui.input(|i| i.time);
                    if self.key_saved_at > 0.0 && now - self.key_saved_at < 2.5 {
                        paint_text(
                            ui,
                            "SAVED",
                            10.0,
                            egui::Color32::from_rgb(120, 210, 255),
                            60.0,
                        );
                    }
                });
                paint_text(
                    ui,
                    "FREE AT STEAMCOMMUNITY.COM/DEV/APIKEY - SAVED, SO YOU ONLY PASTE IT ONCE. USED FOR ANY ITEM WITH A CUSTOM DECAL",
                    11.0,
                    egui::Color32::from_rgb(140, 133, 116),
                    320.0,
                );
                ui.add_space(8.0);
                ui.label(
                    egui::RichText::new(
                        "EVERYTHING HERE IS REMEMBERED BETWEEN RUNS.",
                    )
                    .size(11.0)
                    .weak(),
                );
            });
        if let Some(resp) = &inner {
            rect = Some(resp.response.rect);
        }
        // click anywhere outside the popup and it goes away. `was_open` keeps the click on
        // the cog - which happens on the frame the window first appears - from closing it
        // again immediately.
        if let (true, Some(rect)) = (was_open, rect) {
            let clicked_outside = ctx.input(|i| {
                i.pointer.any_click()
                    && i.pointer
                        .interact_pos()
                        .map(|p| !rect.contains(p))
                        .unwrap_or(false)
            });
            if clicked_outside {
                open = false;
            }
        }
        self.show_settings = open;
        let zoom_changed =
            (self.settings.zoom, self.settings.auto_zoom, self.settings.sharp_text) != before_zoom;
        if self.settings.layout != before
            || self.settings.web_api_key != before_key
            || self.settings.overflow != before_overflow
            || zoom_changed
        {
            if let Err(err) = crate::settings::save(&crate::settings::path(), &self.settings) {
                eprintln!("[settings] save failed: {err}");
            }
        }
    }
}

impl App {
    /// Draw the active backpack: 10x5 grid, centred, plus the page strip.
    fn backpack(&mut self, ui: &mut egui::Ui, plan: &Plan, editable: bool, width: Option<f32>) {
        // Searching the CURRENT bag gathers the matches from every page onto page 1, the way
        // a creative inventory does, instead of leaving them scattered where they live.
        let filtering = !editable && self.filters.is_active();
        let mut hits: Vec<u64> = Vec::new();
        if filtering {
            hits = plan
                .items
                .iter()
                .filter(|i| self.filters.matches(i))
                .map(|i| i.id)
                .collect();
            // Build the lookup once: a linear scan inside the comparator made a full
            // 4,000-item bag O(n² log n) every frame.
            let positions: HashMap<u64, u32> =
                plan.items.iter().map(|i| (i.id, i.pos)).collect();
            hits.sort_by_key(|id| positions.get(id).copied().unwrap_or(u32::MAX));
        }
        // The strip always shows the real bag's pages; a page with no matches just dims,
        // the way TF2 greys out an empty page.
        let pages = plan.slots.div_ceil(PER_PAGE).max(plan.pages).max(1);
        self.page_plan = self.page_plan.clamp(1, pages);
        self.page_live = self.page_live.clamp(1, pages);
        let page = if editable {
            self.page_plan
        } else {
            self.page_live
        };

        // an explicit width wins: in side-by-side the panel rect is pinned, but
        // ui.max_rect() can still report the parent's width and blow the cells up
        let panel_w = width.unwrap_or_else(|| ui.max_rect().width());
        let avail_h = ui.available_height();
        // The bag grows with the window instead of staying at a fixed size and collecting
        // margins: 104 pt cells at the design width, up to 2x that on a maximised window.
        // The height fit is the limit, so all ROWS rows plus the page strip stay visible.
        let grow = (ui.ctx().screen_rect().width() / 1304.0).clamp(1.0, 1.8);
        let by_w = ((panel_w - 8.0) / COLS as f32) - GAP;
        // Reserve the page strip plus a real gap above the filter bar. The strip wraps, so the
        // reserve has to follow its row count: 2 rows at 40 pages, 3 at 80 (the 4,000-item cap).
        let (_, strip_rows) = pager_layout(pages, panel_w);
        let reserve = 40.0 + strip_rows as f32 * (13.0 + 3.0);
        let by_h = (ui.available_height() - reserve) / ROWS as f32;
        // side-by-side halves the width, so a hard 54pt floor would push the grid past the
        // column and clip the right panel. Let small panels shrink further.
        // the cell never exceeds what the width allows: a hard 54pt floor made the grid
        // overflow its column at higher zoom and clip the right-hand panel
        let cell = by_w.min(by_h).clamp(24.0, 104.0 * grow);
        let grid_w = COLS as f32 * cell + (COLS - 1) as f32 * GAP;
        let pad_x = ((panel_w - grid_w) / 2.0).max(0.0);
        let label_px = (cell * 0.105).clamp(9.0, 12.0);
        // centre the block (grid + page strip) in whatever height is left, instead of
        // pinning it to the top and leaving a dead band underneath
        // egui's item_spacing.y provides the 3 pt row gap; only ROWS-1 gaps exist.
        let grid_h = ROWS as f32 * cell + (ROWS - 1) as f32 * ROW_GAP;
        let top_pad = ((avail_h - (grid_h + reserve)) * 0.5).max(2.0);
        ui.add_space(top_pad);

        let start = (page - 1) * PER_PAGE + 1;
        let mut clicked: Option<(u32, Option<u64>, bool, bool, bool)> = None;
        // empty-plan mode: what is still missing from the plan (highlighted on the left) and
        // whether the CURRENT side should dim the items already dragged over
        let unplaced: std::collections::BTreeSet<u64> = self
            .editor
            .as_ref()
            .map(|e| e.unplaced())
            .unwrap_or_default();
        let empty_mode = self.editor.as_ref().map(|e| e.empty_plan).unwrap_or(false);

        for row in 0..ROWS {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = GAP;
                ui.add_space(pad_x);
                for col in 0..COLS {
                    let pos = start + row * COLS + col;
                    // the CURRENT panel is read-only, but in side-by-side it is the source
                    // you drag *from*, so its cells must still sense drags
                    let drag_source = editable
                        || self.settings.layout == crate::settings::LayoutMode::SideBySide;
                    // CURRENT is read-only, but it must still take clicks so items can be
                    // selected there (in single view as well as side-by-side). Dragging out
                    // of it is only wired up when it is a drag source.
                    let sense = if drag_source {
                        egui::Sense::click_and_drag()
                    } else {
                        egui::Sense::click()
                    };
                    let (rect, resp) = ui.allocate_exact_size(egui::vec2(cell, cell), sense);

                    let item_id = if editable {
                        self.editor.as_ref().and_then(|e| e.layout.get(&pos).copied())
                    } else if filtering {
                        let idx = (pos.saturating_sub(1)) as usize;
                        hits.get(idx).copied()
                    } else {
                        plan.items.iter().find(|i| i.pos == pos).map(|i| i.id)
                    };
                    // "HIDE DUPLICATE WEAPONS" really hides: the extra copies are drawn as
                    // empty slots, not dimmed items. Clicking one cannot select it either.
                    // hides duplicates from CURRENT only - the plan shows what you put in it
                    let hidden_by_dupe_filter = !editable
                        && self.filters.hide_dupes
                        && item_id
                            .map(|id| self.filters.hidden_dupes.contains(&id))
                            .unwrap_or(false);
                    // Filters remove items from CURRENT entirely (Minecraft-style), rather
                    // than greying them out. The planned side ignores filters.
                    let hidden_by_filter = !editable
                        && item_id
                            .and_then(|id| plan.items.iter().find(|i| i.id == id))
                            .map(|i| !self.filters.matches(i))
                            .unwrap_or(false);
                    let item = if hidden_by_dupe_filter || hidden_by_filter {
                        None
                    } else {
                        item_id.and_then(|id| plan.items.iter().find(|i| i.id == id))
                    };
                    // selection is editor state, so it shows on CURRENT too - that is how
                    // you pick several items there and drag them across as one block
                    let selected = item_id
                        .map(|id| {
                            self.editor
                                .as_ref()
                                .map(|e| e.selection.contains(&id))
                                .unwrap_or(false)
                        })
                        .unwrap_or(false);
                    let missing = !editable
                        && item_id.map(|id| unplaced.contains(&id)).unwrap_or(false);
                    // The filter belongs to the CURRENT bag: anything it excludes goes
                    // grey there. The planned side shows what you put in it and must never
                    // be dimmed by a filter. In empty-plan mode, CURRENT also dims the items
                    // already dragged into the plan.
                    let dim = !editable && empty_mode && item_id.is_some() && !missing;
                    // While dragging, egui reports hover on the source cell, so use geometry
                    // to highlight the real drop target. Empty cells never get a hover border.
                    let dragging = self
                        .editor
                        .as_ref()
                        .map(|e| e.dragging.is_some())
                        .unwrap_or(false);
                    let pointer_here = ui.input(|i| {
                        i.pointer
                            .interact_pos()
                            .map(|p| rect.contains(p))
                            .unwrap_or(false)
                    });
                    let hovered = if dragging {
                        pointer_here && item_id.is_some()
                    } else {
                        resp.hovered() && item_id.is_some()
                    };
                    // The game empties the source slot while an item is dragged.
                    let dragging_id = self.editor.as_ref().and_then(|e| e.dragging);
                    let hidden_source = dragging && item_id.is_some() && item_id == dragging_id;
                    let drawn_item = if hidden_source { None } else { item };
                    let hovered = hovered && !hidden_source;
                    let tex = drawn_item.and_then(|i| self.tex(i));

                    let decal_tex = item
                        .and_then(|i| i.decal)
                        .and_then(|d| self.textures.get(&dkey(d)));
                    paint_cell(
                        &ui.painter_at(rect),
                        rect,
                        drawn_item,
                        tex,
                        decal_tex,
                        CellState {
                            selected,
                            hovered,
                            dim,
                            missing,
                            show_rarity: self.filters.rarity,
                        },
                        label_px,
                    );

                    // a drag can begin on either panel in side-by-side; the drop is handled
                    // by the editable one
                    if drag_source && !hidden_by_dupe_filter {
                        let r = resp.clone();
                        if r.drag_started() {
                            if let (Some(e), Some(id)) = (&mut self.editor, item_id) {
                                if !e.selection.contains(&id) {
                                    e.select_only(id);
                                }
                                e.dragging = Some(id);
                                e.drag_from_plan = editable;
                            }
                        }
                    }

                    // Dragging an item from the plan back onto CURRENT returns it home.
                    // Only the read-only panel does this, so a drop on the plan still
                    // means "put it here".
                    if !editable && drag_source && !hidden_by_dupe_filter {
                        let pointer_here = ui.input(|i| {
                            i.pointer
                                .interact_pos()
                                .map(|p| rect.contains(p))
                                .unwrap_or(false)
                        });
                        if pointer_here && ui.input(|i| i.pointer.any_released()) {
                            if let Some(e) = &mut self.editor {
                                // a drag that began in CURRENT is not a plan edit
                                if let (Some(id), true) = (e.dragging, e.drag_from_plan) {
                                    let mut ids: Vec<u64> = if e.selection.contains(&id) {
                                        e.selection.iter().copied().collect()
                                    } else {
                                        vec![id]
                                    };
                                    ids.sort_unstable();
                                    let n = ids.len();
                                    e.return_to_live(&ids);
                                    self.message = format!("returned {n} item(s) to current");
                                }
                            }
                        }
                    }

                    // Two-step tool use: a paint can or tag was armed from the right-click
                    // menu, so this click chooses its target instead of changing selection.
                    let mut tool_consumed = false;
                    if resp.clicked() && !hidden_by_dupe_filter {
                        if let (Some(tool), Some(target)) = (self.pending_tool, item) {
                            let valid = match tool {
                                PendingTool::Paint(_) => target.paintable,
                                PendingTool::Name(_, _) => true,
                            };
                            if valid {
                                match tool {
                                    PendingTool::Paint(paint) => {
                                        self.pending_action = Some(act::Action::Paint {
                                            paint,
                                            item: target.id,
                                            pattern: 0,
                                        });
                                    }
                                    PendingTool::Name(tag, description) => {
                                        // Pre-fill the form; the name/description text still
                                        // has to be typed before the action can be prepared.
                                        self.form_action = if description {
                                            ActionKind::Describe
                                        } else {
                                            ActionKind::Name
                                        };
                                        self.form_tool = tag.to_string();
                                        self.form_item = target.id.to_string();
                                        self.form_error =
                                            "type the name/description in the NAME field, then PREPARE".into();
                                    }
                                }
                                self.pending_tool = None;
                                self.show_actions = true;
                                tool_consumed = true;
                            } else {
                                self.message =
                                    "That item is not paintable (no capabilities.paintable)".into();
                            }
                        }
                    }

                    if (editable || drag_source) && !hidden_by_dupe_filter && !tool_consumed {
                        let r = resp.clone();
                        // A greyed-out CURRENT item is already in the plan: clicking it used
                        // to select it anyway, so a "select the rest" sweep quietly picked up
                        // items the user could see were unavailable.
                        if r.clicked() && !dim {
                            let m = ui.input(|i| i.modifiers);
                            // Alt or Ctrl adds/removes one item, Shift selects a range
                            let toggle = m.command || m.ctrl || m.alt;
                            clicked = Some((pos, item_id, m.shift, toggle, m.alt));
                        }
                        // Geometry, not `contains_pointer()`: while a drag is in progress
                        // the widget it started on owns the pointer, so every other cell
                        // reports contains_pointer() == false and the drop never lands.
                        let pointer_here = ui.input(|i| {
                            i.pointer
                                .interact_pos()
                                .map(|p| rect.contains(p))
                                .unwrap_or(false)
                        });
                        if pointer_here
                            && ui.input(|i| i.pointer.any_released())
                            && self.editor.as_ref().and_then(|e| e.dragging).is_some()
                        {
                            if let Some(e) = &mut self.editor {
                                // keep `dragging` set: move_selection_to uses it as the
                                // anchor so a multi-item drop keeps its shape. Clearing it
                                // first anchored the block on the wrong item.
                                if let Some(id) = e.dragging {
                                    let n = e.selection.len().max(1);
                                    // A multi-selection inserts (keeps its shape); a single
                                    // item swaps with the cell it lands on. Inserting a
                                    // single item into a full bag would shift a whole row.
                                    if e.selection.contains(&id) && e.selection.len() > 1 {
                                        e.move_selection_to(pos);
                                    } else {
                                        e.select_only(id);
                                        e.place(id, pos);
                                    }
                                    // Follow the *drop slot*, not the dragged item: after
                                    // an insert the dragged id is not necessarily the first
                                    // one placed, and a drop that spills must flip to the
                                    // page it actually landed on.
                                    let page_hit = (pos - 1) / crate::editor::SLOTS_PER_PAGE + 1;
                                    self.page_plan = page_hit;
                                    self.message = format!(
                                        "MOVED {n} ITEM(S) TO PAGE {page_hit}, SLOT {pos}"
                                    );
                                    e.dragging = None;
                                }
                            }
                        }
                    }

                    // The game selects the item under the cursor before showing its menu.
                    // Empty cells have no menu; AUTO REFINED lives in the ACTIONS panel.
                    if let (Some(it), Some(id)) = (item, item_id) {
                        if let Some(e) = &mut self.editor {
                            e.select_only(id);
                        }
                        resp.context_menu(|ui| {
                            ui.label(egui::RichText::new(&it.name).strong());
                            ui.separator();
                            for suggestion in act::suggestions_for_item(it) {
                                if ui.button(suggestion.label()).clicked() {
                                    let usable = act::UsableItem {
                                        id: it.id,
                                        name: it.name.clone(),
                                        defindex: it.defindex,
                                        suggestions: vec![suggestion],
                                    };
                                    self.apply_suggestion(&usable, suggestion);
                                    self.show_actions = true;
                                }
                            }
                            if it.paintable {
                                let cans: Vec<(String, u64)> = plan
                                    .items
                                    .iter()
                                    .filter(|p| {
                                        act::suggestions_for_item(p)
                                            .contains(&act::Suggestion::Paint)
                                    })
                                    .map(|p| (p.name.clone(), p.id))
                                    .collect();
                                if !cans.is_empty() {
                                    ui.menu_button("PAINT WITH", |ui| {
                                        for (name, paint) in &cans {
                                            if ui.button(name).clicked() {
                                                self.pending_action = Some(act::Action::Paint {
                                                    paint: *paint,
                                                    item: it.id,
                                                    pattern: 0,
                                                });
                                                self.show_actions = true;
                                            }
                                        }
                                    });
                                }
                            }
                            // The game's rename / describe menus hang off the TARGET item
                            // and use the first owned tag, not a specific tool instance.
                            for (suggestion, label) in [
                                (act::Suggestion::Name, "NAME WITH"),
                                (act::Suggestion::Description, "DESCRIBE WITH"),
                            ] {
                                let tags: Vec<(String, u64)> = plan
                                    .items
                                    .iter()
                                    .filter(|p| {
                                        act::suggestions_for_item(p).contains(&suggestion)
                                    })
                                    .map(|p| (p.name.clone(), p.id))
                                    .collect();
                                if tags.is_empty() {
                                    continue;
                                }
                                ui.menu_button(label, |ui| {
                                    for (name, tag) in &tags {
                                        if ui.button(name).clicked() {
                                            self.form_action = if suggestion
                                                == act::Suggestion::Description
                                            {
                                                ActionKind::Describe
                                            } else {
                                                ActionKind::Name
                                            };
                                            self.form_tool = tag.to_string();
                                            self.form_item = it.id.to_string();
                                            self.form_error =
                                                "type the text in the NAME field, then PREPARE".into();
                                            self.show_actions = true;
                                        }
                                    }
                                });
                            }
                            // War paints are consumed and transformed into a NEW decorated
                            // weapon of a chosen definition; they are never applied to the
                            // item under the cursor. The game's list is schema-driven and
                            // includes definitions the player does not own yet.
                            if act::suggestions_for_item(it)
                                .contains(&act::Suggestion::WarPaint)
                            {
                                let mut defs: Vec<(String, u32)> = plan
                                    .paint_targets
                                    .iter()
                                    .map(|(defindex, name)| (name.clone(), *defindex))
                                    .collect();
                                defs.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
                                defs.dedup_by(|a, b| a.1 == b.1);
                                defs.sort_by(|a, b| a.0.cmp(&b.0));
                                if !defs.is_empty() {
                                    ui.menu_button("TRANSFORM INTO", |ui| {
                                        for (name, defindex) in &defs {
                                            if ui.button(name).clicked() {
                                                self.pending_action =
                                                    Some(act::Action::ConsumePaintKit {
                                                        source_id: it.id,
                                                        target_defindex: *defindex,
                                                    });
                                                self.show_actions = true;
                                            }
                                        }
                                    });
                                }
                            }
                            ui.separator();
                            if ui.button("DELETE ITEM").clicked() {
                                self.pending_action = Some(act::Action::Delete { item: it.id });
                                self.show_actions = true;
                            }
                            if it.kind == Kind::Weapon && it.craftable == Some(true)
                                && ui.button("CRAFT -> SCRAP (add a second weapon)").clicked()
                            {
                                // Never prepare a one-weapon recipe: it cannot succeed.
                                // Hand the user the ACTIONS form with this weapon pre-filled.
                                self.form_action = ActionKind::Craft;
                                self.form_ids = it.id.to_string();
                                self.form_extra = crate::crafting::RECIPE_SCRAP.to_string();
                                self.form_error =
                                    "add one more weapon ID to ITEM IDS, then PREPARE".into();
                                self.show_actions = true;
                            }
                        });
                    }

                    // The game hides the mouseover panel while dragging; egui's
                    // item_spacing.y already supplies the 3 pt row gap.
                    let dragging = self
                        .editor
                        .as_ref()
                        .map(|e| e.dragging.is_some())
                        .unwrap_or(false);
                    if !dragging {
                        if let Some(it) = item {
                            resp.on_hover_ui(|ui| {
                                ui.set_max_width(340.0);
                                item_tooltip(ui, it, Some(pos));
                            });
                        }
                    }
                }
            });
        }

        // Newly granted items sit at position 0 until TF2 assigns them a slot. They have
        // no grid cell, so show them as a separate strip where they can be inspected and
        // used through ACTIONS instead of silently disappearing.
        if !editable {
            let new_items: Vec<&ItemView> = plan.items.iter().filter(|i| i.pos == 0).collect();
            if !new_items.is_empty() {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(format!("NEW / UNPLACED ({})", new_items.len()))
                            .size(11.0)
                            .color(egui::Color32::from_rgb(207, 106, 50)),
                    );
                    ui.label(
                        egui::RichText::new("not in a backpack slot yet - use ACTIONS on them")
                            .size(11.0)
                            .weak(),
                    );
                });
                // Each button needs its own slot: computing one free slot before the loop
                // made two clicks in a row overwrite the same pending placement.
                let mut used: std::collections::BTreeSet<u32> = plan
                    .items
                    .iter()
                    .filter(|i| i.pos > 0)
                    .map(|i| i.pos)
                    .collect();
                ui.horizontal_wrapped(|ui| {
                    for it in new_items {
                        if let Some(t) = self.tex(it) {
                            let sized = egui::load::SizedTexture::new(
                                t.id(),
                                egui::vec2(30.0, 30.0),
                            );
                            ui.add(egui::Image::new(sized));
                        }
                        let label = if it.name.chars().count() > 30 {
                            format!("{}…", it.name.chars().take(29).collect::<String>())
                        } else {
                            it.name.clone()
                        };
                        if ui.button(label)
                            .on_hover_ui(|ui| item_tooltip(ui, it, None))
                            .clicked()
                        {
                            self.message = format!("{} is unplaced (no slot yet)", it.name);
                        }
                        // Valve's pickup panel gives a new item the first free slot when
                        // the player acknowledges it. Offer the same explicit action.
                        if let Some(slot) = (1..=plan.slots).find(|s| !used.contains(s)) {
                            if ui.small_button("PLACE IN BAG").clicked() {
                                used.insert(slot);
                                self.pending_action = Some(act::Action::Place {
                                    item: it.id,
                                    position: slot,
                                });
                            }
                        }
                    }
                });
            }
        }

        // TF2 draws the picked-up item under the cursor: same feedback here
        if editable {
            if let Some(id) = self.editor.as_ref().and_then(|e| e.dragging) {
                if let Some(it) = plan.items.iter().find(|i| i.id == id) {
                    if let Some(p) = ui.input(|i| i.pointer.hover_pos()) {
                        let side = cell * 0.8;
                        let ghost = egui::Rect::from_center_size(p, egui::vec2(side, side));
                        if let Some(t) = self.tex(it) {
                            ui.painter().image(
                                t.id(),
                                ghost,
                                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                                egui::Color32::from_white_alpha(215),
                            );
                        }
                        let held = self.editor.as_ref().map(|e| e.selection.len()).unwrap_or(1);
                        let label = if held > 1 {
                            format!("{}  x{held}", it.name)
                        } else {
                            it.name.clone()
                        };
                        ui.painter().text(
                            egui::pos2(p.x + side * 0.5 + 8.0, p.y),
                            egui::Align2::LEFT_CENTER,
                            label,
                            egui::FontId::proportional(12.0),
                            egui::Color32::from_rgb(250, 242, 214),
                        );
                    }
                }
            }

        }

        let occ: Vec<u32> = if editable {
            match &self.editor {
                Some(e) => (1..=pages)
                    .map(|p| {
                        let lo = (p - 1) * PER_PAGE;
                        e.layout
                            .keys()
                            .filter(|s| **s > lo && **s <= lo + PER_PAGE)
                            .count() as u32
                    })
                    .collect(),
                None => vec![0; pages as usize],
            }
        } else {
            (1..=pages)
                .map(|p| {
                    let lo = (p - 1) * PER_PAGE;
                    plan.items
                        .iter()
                        .filter(|i| i.pos > lo && i.pos <= lo + PER_PAGE)
                        .count() as u32
                })
                .collect()
        };

        ui.add_space(6.0);
        // called from the vertical layout so the rows stack; each row re-applies pad_x
        let hovering_page = if editable {
            pager(ui, &mut self.page_plan, pages, &occ, grid_w, pad_x)
        } else if filtering {
            pager(ui, &mut self.page_live, pages, &occ, grid_w, pad_x)
        } else {
            pager(ui, &mut self.page_live, pages, &occ, grid_w, pad_x)
        };
        ui.add_space(4.0);

        // TF2 lets you drag an item onto the page strip: hover a page button and it
        // flips after tf_backpack_page_button_delay (0.5 s), or drop right on it.
        if editable && self.editor.as_ref().and_then(|e| e.dragging).is_some() {
            let now = ui.input(|i| i.time);
            match hovering_page {
                Some(p) => {
                    match self.page_hover {
                        Some((hp, t)) if hp == p => {
                            if now - t >= 0.5 && self.page_plan != p {
                                self.page_plan = p;
                            }
                        }
                        _ => self.page_hover = Some((p, now)),
                    }
                    if ui.input(|i| i.pointer.any_released()) {
                        if let Some(e) = &mut self.editor {
                            let had = e.dragging.take();
                            if had.is_some() {
                                let n = e.selection.len().max(1);
                                // fill that page's empty slots; never displace or wrap
                                self.page_plan = p;
                                self.message = if e.move_selection_to_page_gap(p) {
                                    format!("moved {n} item(s) to page {p}")
                                } else {
                                    format!("page {p} has no room for {n} item(s)")
                                };
                            }
                        }
                        self.page_hover = None;
                    }
                }
                None => self.page_hover = None,
            }
        } else if editable {
            // Only the editable panel owns the hover timer. In side-by-side the read-only
            // panel is drawn first, and clearing the timer here restarted it every frame,
            // so a drag could never sit on a page button long enough to flip the page.
            self.page_hover = None;
        }



        // A shift range must follow what the filter shows, not what sits between the two
        // clicks in the real bag. Collect that set before borrowing the editor mutably.
        let visible_ids: Option<std::collections::HashSet<u64>> = if self.filters.is_active() {
            self.editor.as_ref().map(|e| {
                e.items
                    .values()
                    .filter(|i| self.filters.matches(i))
                    .map(|i| i.id)
                    .collect()
            })
        } else {
            None
        };
        if let Some((pos, item_id, shift, toggle, _alt)) = clicked {
            if let Some(e) = &mut self.editor {
                match item_id {
                    Some(id) => {
                        if shift {
                            e.extend_to_visible(id, visible_ids.as_ref());
                        } else if toggle {
                            e.toggle(id);
                        } else if e.selection.len() == 1 && e.selection.contains(&id) {
                            // click it again to let go
                            e.selection.clear();
                        } else {
                            e.select_only(id);
                        }
                    }
                    None => {
                        // Clicking empty space clears the selection. Moving is a drag
                        // - a stray click must never relocate anything.
                        if !e.selection.is_empty() {
                            e.selection.clear();
                            self.message.clear();
                        }
                    }
                }
            }
        }
    }
}

/// A TF2-flavoured tab: orange fill when active, cream text.
fn tab_button(ui: &mut egui::Ui, label: &str, active: bool) -> bool {
    let text = egui::RichText::new(label).size(13.0).strong().color(if active {
        egui::Color32::from_rgb(28, 24, 20)
    } else {
        egui::Color32::from_rgb(190, 182, 162)
    });
    let button = egui::Button::new(text)
        .fill(if active {
            egui::Color32::from_rgb(207, 106, 50)
        } else {
            egui::Color32::from_rgb(52, 48, 45)
        })
        .corner_radius(egui::CornerRadius::same(3))
        .min_size(egui::vec2(120.0, 26.0));
    ui.add(button).clicked()
}

#[cfg(test)]
mod quality_tests {
    use super::quality_color;

    /// Values copied from `resource/clientscheme.res`; see the table in `quality_color`.
    #[test]
    fn quality_colours_match_the_game_scheme() {
        let cases = [
            (0u32, (178, 178, 178)),
            (1, (77, 116, 85)),
            (2, (141, 131, 75)),
            (3, (71, 98, 145)),
            (4, (204, 204, 250)),
            (5, (134, 80, 172)),
            (6, (255, 215, 0)),   // Unique is gold, not grey
            (7, (112, 176, 74)),
            (9, (112, 176, 74)),
            (10, (71, 98, 145)),
            (11, (207, 106, 50)),
            (12, (134, 80, 172)),
            (13, (56, 243, 171)),
            (14, (170, 0, 0)),
            (15, (250, 250, 250)),
        ];
        for (q, (r, g, b)) in cases {
            let c = quality_color(q);
            assert_eq!((c.r(), c.g(), c.b()), (r, g, b), "quality {q}");
        }
    }
}

#[cfg(test)]
mod pager_tests {
    use super::pager_layout;

    /// Rows must be even and never exceed 20 per row: 80 pages is 4x20, never 27/27/26.
    #[test]
    fn page_rows_stay_even() {
        // (pages, width, expected per_row, rows)
        let cases = [
            (80u32, 1200.0f32, 20usize, 4usize),
            (40, 1200.0, 20, 2),
            (20, 1200.0, 20, 1),
            (12, 1200.0, 12, 1),
            (30, 1200.0, 15, 2),
            (60, 1200.0, 20, 3),
            (100, 1200.0, 20, 5),
        ];
        for (pages, width, want_per_row, want_rows) in cases {
            let (per_row, rows) = pager_layout(pages, width);
            assert_eq!((per_row, rows), (want_per_row, want_rows), "{pages} pages");
            assert!(per_row <= 20, "{pages} pages: {per_row} per row > 20");
            assert_eq!(rows * per_row >= pages as usize, true, "{pages} pages don't fit");
        }
    }

    /// A narrow strip must still fit every page, wrapping more rows instead of overflowing.
    #[test]
    fn narrow_strip_wraps_without_overflow() {
        let (per_row, rows) = pager_layout(80, 400.0);
        assert!(per_row * rows >= 80, "{per_row}x{rows} cannot hold 80 pages");
        // TF2's page buttons are 25 px with a 3 px gap, not the old 34 px estimate.
        assert!(
            per_row as f32 * (25.0 + 3.0) <= 400.0 + 1.0,
            "row is wider than the strip"
        );
    }
}

#[cfg(test)]
mod quality_filter_tests {
    use super::{quality_label, QualityFilter};

    /// The dropdown must offer every quality the loaded bag actually contains, not a
    /// hardcoded shortlist - a bag with Collector's / Decorated items has to be filterable.
    #[test]
    fn options_cover_every_quality_in_the_bag() {
        let present: Vec<u32> = (0..=15).collect();
        let opts = QualityFilter::options(&present);
        assert_eq!(opts.len(), 17, "any + 16 qualities");
        assert_eq!(opts[0].label(), "ANY QUALITY");
        for (i, q) in (0u32..=15).enumerate() {
            assert_eq!(opts[i + 1].id, Some(q));
            assert_eq!(opts[i + 1].label(), quality_label(q));
        }
        // ids map to the game's names
        assert_eq!(quality_label(6), "UNIQUE");
        assert_eq!(quality_label(11), "STRANGE");
        assert_eq!(quality_label(13), "HAUNTED");
        assert_eq!(quality_label(14), "COLLECTOR'S");
        assert_eq!(quality_label(15), "DECORATED");
    }

    /// Filtering matches exactly one id, and "any" matches everything (Haunted used to
    /// test `q == 7`, which is Community - that is what this pins down).
    #[test]
    fn filter_matches_only_its_own_quality() {
        let haunted = QualityFilter { id: Some(13) };
        assert!(haunted.test(13));
        assert!(!haunted.test(7), "7 is Community, not Haunted");
        assert!(QualityFilter::any().test(0));
        assert!(QualityFilter::any().test(15));
    }
}

#[cfg(test)]
mod font_tests {
    use super::load_font;

    /// The app must find `assets/` whether it is launched from the repo root or from `app/`
    /// (cargo test runs with the crate root as CWD, so this covers the `../assets` branch).
    #[test]
    fn font_resolves_from_either_root() {
        let bytes = load_font().expect("font in assets/");
        assert!(bytes.len() > 10_000, "suspiciously small font: {} bytes", bytes.len());
        // TrueType magic: 0x00010000 or 'true' / 'OTTO'
        let magic = &bytes[..4];
        assert!(
            magic == [0x00, 0x01, 0x00, 0x00] || magic == b"true" || magic == b"OTTO",
            "not a font: {magic:?}"
        );
    }
}

#[cfg(test)]
mod theme_tests {
    use super::install_theme;
    use eframe::egui;

    /// egui 0.31 follows the OS theme unless told otherwise; a Windows box in light mode
    /// used to leave our panels dark and every widget white.
    #[test]
    fn theme_is_pinned_dark() {
        let ctx = egui::Context::default();
        install_theme(&ctx, crate::settings::default_zoom());
        assert_eq!(ctx.theme(), egui::Theme::Dark, "theme preference must be Dark");
        let v = ctx.style().visuals.clone();
        assert!(v.dark_mode, "visuals must be the dark set");
        assert_eq!(
            (v.panel_fill.r(), v.panel_fill.g(), v.panel_fill.b()),
            (super::PANEL_BG.0, super::PANEL_BG.1, super::PANEL_BG.2),
            "panel colour must be ours, not egui's default"
        );
        // a widget colour that would be near-white under the light theme
        assert!(v.widgets.inactive.bg_fill.r() < 120, "buttons must not be light");
    }
}
#[cfg(test)]
mod dupe_filter_tests {
    use super::{hidden_duplicate_weapons, Filters};
    use crate::pipeline::ItemView;
    use crate::rules::Kind;

    fn item(id: u64, defindex: u32, craftable: bool, tradable: bool) -> ItemView {
        ItemView {
            equipped: Vec::new(),
            is_new: false,
            paintkit: None,
            wear: String::new(),
            strange_rank: None,
            decal: None,
            pos: id as u32,
            id,
            defindex,
            name: "Scattergun".into(),
            weapon: String::new(),
            quality: 6, // Unique
            level: 1,
            slot: "primary".into(),
            class: "scout".into(),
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
        }


    }

    /// One copy stays visible and it must be the uncraftable one: those are the copies
    /// Master Of Noob keeps at the end, the craftable duplicates are the ones to hide.
    #[test]
    fn keeps_the_uncraftable_copy() {
        let items = vec![
            item(1, 200, true, true),  // craftable+tradable  -> hidden
            item(2, 200, false, true), // uncraftable         -> kept
            item(3, 200, true, false), // untradable only     -> hidden
        ];
        let hidden = hidden_duplicate_weapons(&items);
        assert!(!hidden.contains(&2), "the uncraftable copy must stay visible");
        assert!(hidden.contains(&1) && hidden.contains(&3));
        assert_eq!(hidden.len(), 2);
    }

    /// Untradable beats craftable when there is no uncraftable copy.
    #[test]
    fn prefers_untradable_over_craftable() {
        let items = vec![
            item(10, 300, true, true),
            item(11, 300, true, false),
        ];
        let hidden = hidden_duplicate_weapons(&items);
        assert!(!hidden.contains(&11), "untradable copy should be kept");
        assert!(hidden.contains(&10));
    }

    /// Only unique weapons take part; cosmetics and other qualities are untouched.
    #[test]
    fn ignores_non_unique_and_non_weapons() {
        let mut hat = item(20, 400, true, true);
        hat.kind = Kind::Cosmetic;
        let mut strange = item(21, 200, true, true);
        strange.quality = 11;
        let items = vec![hat, strange];
        assert!(hidden_duplicate_weapons(&items).is_empty());
    }

    /// MISSING FROM PLAN must filter like the search box: non-matching items are removed and
    /// the matches gather at the front, instead of the cells going blank in their old places.
    #[test]
    fn missing_from_plan_is_a_filter_like_the_others() {
        let mut f = Filters::default();
        assert!(f.matches(&item(1, 205, true, true)), "no filter matches everything");

        f.missing_only = true;
        f.unplaced_items = [2u64].into_iter().collect();
        assert!(!f.matches(&item(1, 205, true, true)), "in the plan, so filtered out");
        assert!(f.matches(&item(2, 205, true, true)), "still unplaced, so kept");
    }
}
#[cfg(test)]
mod icon_pick_tests {
    use super::{pick_icon, IconPick};
    use crate::pipeline::ItemView;
    use crate::rules::Kind;

    fn item(name: &str, icon: &str, icon_url: &str) -> ItemView {
        ItemView {
            equipped: Vec::new(),
            is_new: false,
            paintkit: None,
            decal: None,
            pos: 1,
            id: 1,
            defindex: 16391,
            name: name.to_string(),
            weapon: String::new(),
            quality: 6,
            level: 1,
            slot: "".into(),
            class: "all-class".into(),
            kind: Kind::Tool,
            halloween: false,
            craftable: Some(true),
            paintable: false,
            tradable: Some(true),
            uses: 0,
            marketable: Some(true),
            info: Vec::new(),
            icon: icon.to_string(),
            icon_url: icon_url.to_string(),
            icon_url_alt: String::new(),
            desc: String::new(),
            grade: Some("mythical".into()),
            strange_rank: None,
            wear: String::new(),
        }
    }

    /// The bug: a war paint with a community icon_url showed Valve's blank canvas instead
    /// of its pattern, because the community branch came first.
    #[test]
    fn war_paint_wins_over_the_generic_community_icon() {
        let it = item("Smissmas Sweater War Paint", "", "abc123");
        match pick_icon(&it, false) {
            Some((key, IconPick::Url(url, _))) => {
                assert_eq!(key, 16391);
                assert!(url.contains("/assets/warpaint/16391.png"), "{url}");
            }
            other => panic!("expected the itempedia warpaint url, got {:?}", other.is_some()),
        }
    }

    #[test]
    fn ordinary_items_still_prefer_the_vpk() {
        let it = item("Scattergun", "backpack/weapons/c_scattergun", "abc123");
        match pick_icon(&it, true) {
            Some((_, IconPick::Vpk(path))) => assert_eq!(path, "backpack/weapons/c_scattergun"),
            _ => panic!("the VPK path must win for normal items"),
        }
    }

    #[test]
    fn no_icon_and_no_url_is_none() {
        assert!(pick_icon(&item("Craft Bar Level 1", "", ""), false).is_none());
    }
    /// Every character of a drawn label must have a real glyph in the atlas. A missing one
    /// comes out as the hatched replacement box - the "broken W" that keeps coming back.
    fn check_labels(ctx: &eframe::egui::Context, size: f32, ppp: f32) {
        use eframe::egui;
        let samples = [
            "WRAP ONTO THE NEXT PAGE",
            "REFUSE THE MOVE - LEAVE EVERYTHING WHERE IT WAS",
            "SLIDE THE BLOCK LEFT - IT STAYS ON THE PAGE",
            "TEXT RENDERING",
            "CURRENT - LIVE FROM STEAM, READ ONLY",
        ];
        for text in samples {
            let job = egui::text::LayoutJob::single_section(
                text.to_owned(),
                egui::TextFormat {
                    font_id: egui::FontId::proportional(size),
                    color: egui::Color32::WHITE,
                    ..Default::default()
                },
            );
            let galley = ctx.fonts(|f| f.layout_job(job));
            for row in &galley.rows {
                for g in &row.glyphs {
                    if g.chr.is_whitespace() {
                        continue;
                    }
                    assert!(
                        g.uv_rect.size.x > 0.0 && g.uv_rect.size.y > 0.0,
                        "{:?} at {size}px ppp {ppp} in {:?} has no glyph",
                        g.chr,
                        text
                    );
                }
            }
        }
    }

    #[test]
    fn every_label_glyph_is_in_the_atlas() {
        use eframe::egui;
        use super::install_theme;
        let ctx = egui::Context::default();
        install_theme(&ctx, crate::settings::default_zoom());
        // fonts only exist once a frame has run; check the scale the app really uses
        for ppp in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            ctx.set_pixels_per_point(ppp);
            let _ = ctx.run(Default::default(), |_| {});
            for size in [11.0f32, 12.0, 13.0, 15.0] {
                check_labels(&ctx, size, ppp);
            }
        }
        return;
        let samples = [
            "WRAP ONTO THE NEXT PAGE",
            "REFUSE THE MOVE - LEAVE EVERYTHING WHERE IT WAS",
            "SLIDE THE BLOCK LEFT - IT STAYS ON THE PAGE",
            "TEXT RENDERING",
            "CURRENT - LIVE FROM STEAM, READ ONLY",
        ];
        for text in samples {
            let job = egui::text::LayoutJob::single_section(
                text.to_owned(),
                egui::TextFormat {
                    font_id: egui::FontId::proportional(11.0),
                    color: egui::Color32::WHITE,
                    ..Default::default()
                },
            );
            let galley = ctx.fonts(|f| f.layout_job(job));
            for row in &galley.rows {
                for g in &row.glyphs {
                    if g.chr.is_whitespace() {
                        continue; // spaces have no texture
                    }
                    assert!(
                        g.uv_rect.size.x > 0.0 && g.uv_rect.size.y > 0.0,
                        "{:?} in {:?} has no glyph in the atlas",
                        g.chr,
                        text
                    );
                }
            }
        }
    }

    #[test]
    fn probe_w_vs_missing() {
        use eframe::egui;
        use super::install_theme;
        let ctx = egui::Context::default();
        install_theme(&ctx, crate::settings::default_zoom());
        ctx.set_pixels_per_point(1.5);
        let _ = ctx.run(Default::default(), |_| {});
        for text in ["W\u{2603}", "\u{2603}", "WRAP", "W"] {
            let job = egui::text::LayoutJob::single_section(
                text.to_owned(),
                egui::TextFormat {
                    font_id: egui::FontId::proportional(11.0),
                    color: egui::Color32::WHITE,
                    ..Default::default()
                },
            );
            let galley = ctx.fonts(|f| f.layout_job(job));
            let mut out = String::new();
            for row in &galley.rows {
                for g in &row.glyphs {
                    out.push_str(&format!(
                        "{:?}={:.1}x{:.1} adv{:.1}  ",
                        g.chr, g.uv_rect.size.x, g.uv_rect.size.y, g.advance_width
                    ));
                }
            }
            println!("{text:?}: {out}");
        }
    }

    /// The real W is wider than it is tall; the hatched replacement box is taller than it
    /// is wide. That difference is enough to catch the broken W at whatever size it breaks.
    #[test]
    fn the_w_is_not_the_replacement_box() {
        use eframe::egui;
        use super::install_theme;
        let ctx = egui::Context::default();
        install_theme(&ctx, crate::settings::default_zoom());
        ctx.set_pixels_per_point(1.5);
        let _ = ctx.run(Default::default(), |_| {});
        let mut bad = Vec::new();
        for size in [9.0f32, 10.0, 11.0, 12.0, 13.0, 14.0, 15.0, 18.0, 24.0] {
            let job = egui::text::LayoutJob::single_section(
                "W".to_owned(),
                egui::TextFormat {
                    font_id: egui::FontId::proportional(size),
                    color: egui::Color32::WHITE,
                    ..Default::default()
                },
            );
            let galley = ctx.fonts(|f| f.layout_job(job));
            let g = &galley.rows[0].glyphs[0];
            let (w, h) = (g.uv_rect.size.x, g.uv_rect.size.y);
            if w <= h {
                bad.push(format!("{size}px -> {w:.1}x{h:.1} (looks like the box)"));
            }
        }
        assert!(bad.is_empty(), "broken W at: {bad:?}");
    }

    /// Same call the radio labels make: painter.layout with a wrap width.
    #[test]
    fn painter_layout_w_keeps_its_glyph() {
        use eframe::egui;
        use super::install_theme;
        let ctx = egui::Context::default();
        install_theme(&ctx, crate::settings::default_zoom());
        let mut out = Vec::new();
        let _ = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let galley = ui.painter().layout(
                    "WRAP ONTO THE NEXT PAGE".to_owned(),
                    egui::FontId::proportional(11.0),
                    egui::Color32::WHITE,
                    320.0,
                );
                for row in &galley.rows {
                    for g in &row.glyphs {
                        out.push((g.chr, g.uv_rect.size.x, g.uv_rect.size.y));
                    }
                }
            });
        });
        let w = out.iter().find(|(c, _, _)| *c == 'W').expect("no W");
        assert!(
            w.1 > w.2,
            "the W came out {:.1}x{:.1} - that is the replacement box",
            w.1,
            w.2
        );
    }

    /// Which pixel scales this machine rasterises cleanly - and the app's own 1.4375 must
    /// be one of them.
    #[test]
    fn report_which_scales_are_clean() {
        use super::renders_cleanly_at;
        let mut clean = Vec::new();
        let mut broken = Vec::new();
        let mut ppp = 1.0f32;
        while ppp <= 2.01 {
            if renders_cleanly_at(ppp) {
                clean.push(format!("{ppp:.3}"));
            } else {
                broken.push(format!("{ppp:.3}"));
            }
            ppp += 0.0625;
        }
        println!("clean: {clean:?}");
        println!("broken: {broken:?}");
        assert!(
            renders_cleanly_at(1.4375),
            "the scale the app uses (1.25 x 1.15) has to render cleanly"
        );
    }

    /// pick_zoom never returns a zoom whose real pixel scale is broken.
    #[test]
    fn auto_zoom_finds_a_clean_scale() {
        use super::{pick_zoom, renders_cleanly_at};
        for native in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            let zoom = pick_zoom(&crate::settings::Settings::default(), native);
            assert!((0.7..=2.0).contains(&zoom), "zoom {zoom} out of range");
            assert!(
                renders_cleanly_at(native * zoom),
                "native {native} picked {zoom} -> {} , which is broken",
                native * zoom
            );
        }
    }

    /// Every row of the page strip must use the same button width, so a short last row
    /// cannot stretch its buttons and make the rows look uneven.
    #[test]
    fn page_strip_keeps_one_button_width() {
        use super::pager_layout;
        for pages in [7u32, 12, 30, 57, 80] {
            for width in [600.0f32, 900.0, 1200.0] {
                let (per_row, rows) = pager_layout(pages, width);
                assert!(per_row >= 1 && rows >= 1);
                assert!(
                    per_row * rows >= pages as usize,
                    "{pages} pages at {width}px: {per_row}x{rows} does not cover them"
                );
                assert!(per_row <= 20, "TF2 caps the strip at 20 per row");
            }
        }
    }

    /// The game's backpack is 576 px wide and fits exactly 20 page buttons per row,
    /// so 80 pages occupy four rows. A 34 px minimum button only fitted 15 and made
    /// 80 pages wrap to six rows.
    #[test]
    fn page_strip_matches_game_metrics() {
        use super::pager_layout;
        let (per_row, rows) = pager_layout(80, 576.0);
        assert_eq!(per_row, 20);
        assert_eq!(rows, 4);
    }
}
