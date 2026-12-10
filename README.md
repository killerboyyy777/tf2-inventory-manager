# TF2 Inventory Manager

A standalone Windows desktop app for rearranging a Team Fortress 2 backpack and, when you
explicitly ask for it, using items through the same connection. It talks to the Steam Game
Coordinator through the local Steam client — **no DLL injection, no TF2 process, no credentials,
no game server**.

Built with Rust + egui. The backpack is drawn to look and behave like the in-game one: 10×5 slots
per page, TF2 Build typeface, quality-tinted slots, drag an item between slots or across pages.

This is a local fork of [Repurify/tf2-inventory-manager](https://github.com/Repurify/tf2-inventory-manager),
extended with GC item actions and offline name/icon caches. The badge and release links on
the upstream project do not apply to this build.

## Install (no coding needed)

1. Copy `TF2 Sorter.exe` and the `cache` folder into one writable folder (a Desktop folder is fine).
2. Start **Steam** and log in. **Close Team Fortress 2** if it is running.
3. Double-click **`TF2 Sorter.exe`**. Windows may show "Windows protected your PC" because the
   app is unsigned: choose **More info → Run anyway**.
4. The bundled `cache` files give instant, offline item names and icons. If they are missing,
   the app fetches them once from public mirrors and stores them beside the exe.

You should see your own backpack. Nothing is changed until you press **Apply**, and every
Apply makes a backup first. The folder must stay writable (the app writes settings, plans,
backups and a small appid file there).

### If something looks wrong

| Symptom | Fix |
|---|---|
| "steam_api64.dll not found" / no item icons | The app searches every drive for TF2. If yours is somewhere unusual, set `STEAM_API_DLL` to the full path of `...\Team Fortress 2\bin\x64\steam_api64.dll` |
| Nothing loads, no items | Steam must be running and logged in, and TF2 must be closed |
| "Windows protected your PC" | More info → Run anyway (the exe is not code-signed) |
| Icons stay empty on first run | Give it a moment, the first launch decodes them from your game's VPKs |

## Without TF2 installed

The game files are optional. Steam still needs to be running and logged in, but the app can
fetch everything it needs for names and icons once and cache it:

| Cache file | What it supplies | Source |
|---|---|---|
| `cache/items_game.txt` | item definitions, attributes, recipes | SteamDatabase's GameTracking-TF2 mirror |
| `cache/tf_english.txt` | readable item names, strange ranks, accents | Valve's `tf/resource/tf_english.txt` from the same tracker |
| `cache/schema_items.json` | backpack icon URLs when there is no local VPK | public, auto-refreshed economy schema mirror |

All three are downloaded on first use and then work offline. `TF_LOCALE_TXT` still overrides the
localisation file if you want a different language. With the game installed, its own VPK textures
and localisation take precedence; without it, names come from the cached Valve file and icons from
the CDN URLs. Quality colours are built in, so the backpack looks the same either way.

## What it does

- **Two inventories.** `CURRENT` is what Steam reports; `PLANNED` is your draft. Nothing is sent to
  the GC until you press **Apply**, and Apply asks first.
- **Drag and drop.** Click to pick up, click again to place; or hold and drag. Hovering a page
  number mid-drag flips the page after 0.5 s (`tf_backpack_page_button_delay`), and dropping straight
  onto a page number sends the selection there.
- **Selection.** Click, Ctrl-click to toggle, Shift-click for a range. `Select all (n)` /
  `Select matching (n)` selects whatever the filters currently match, and the button says which.
- **Tooltips.** Built from the schema's full attribute descriptions, sorted neutral → positive →
  negative like the game: weapon stats, unusual effects, killstreaks, strange ranks and parts,
  paint colour, style, holiday restrictions, gift/craft credits, equipped classes, limited uses,
  collection / item-set / loot-list sections and the game's combined trade flags. Decorated names
  read `<Paintkit> <Weapon> (<Wear>)` with a `<Grade> Grade <Type> (<Wear>)` rarity line.
- **Filters.** Name, quality, kind, class, craftable / tradable / Halloween. The quality list is built
  from the qualities actually in your bag, so Collector's or Decorated only appear if you own one.
- **Sorting.** Class → slot → name, or by name / quality / level / defindex / slot / date,
  ascending or descending, applied to the whole bag or just the selection. The Rarity / Type /
  Class / Slot / Date buttons mirror the game's five sort controls.
- **Right-click menus.** The game selects the item under the cursor before opening its menu;
  empty cells have none. Menus are per item (Use, Unbox, Name With, Describe With, Paint With,
  Transform Into, Delete Item, Craft → Scrap) and the pages flip with PageUp / PageDown, wrap
  like the client, `X` deletes the selection through confirmation and `Escape` cancels a
  pending tool or drag. Search matches the entire localized description, not just the name.
- **Dedupe uniques.** One copy of every distinct Unique weapon is collected at the end in class →
  slot order; craftable+tradeable duplicates are packed at the front so they can be turned into
  metal; ineligible duplicates sit just behind them.
- **Rarity borders.** A three-state control (Off / All / Marketable only), off by default like
  `cl_showbackpackrarities 0`. The game's own palette, read from `resource/clientscheme.res` —
  Unique gold, Haunted teal, Decorated white, Collector's red, and so on. Only a border is drawn,
  never a slot-wide tint. Filtered-out slots dim completely, border included.
- **New/unplaced items.** Items the GC reports at position 0 (the client's "unacknowledged"
  state) are shown in a **NEW / UNPLACED** strip instead of being dropped. By default the app
  automatically places all of them into the first free slots on startup (backup first, then
  a fresh-cache verification) — this deliberately goes beyond the game client, which waits
  for the player to accept the pickup panel. Set `TF2SORTER_NO_AUTO_PLACE=1` to keep the
  client's behavior; **PLACE IN BAG** in the strip then moves items one at a time.
- **Backups.** Every apply writes `backups/layout-<unix>.txt` first; `undo` puts it back.
- **Scale.** 4,000 items / 80 pages (the current cap), with the bag growing as the window does.

## Item actions (opt-in)

The **ACTIONS** button in the toolbar opens a second panel. It never runs on its own: you pick an
action, review the exact item IDs and the raw GC packet, then press **YES, SEND TO THE GC**. The
result is checked against a fresh backpack refresh and shown as a before/after diff.

- **Use item** — the generic consumable path: Gift-Wrapped Stuffed Stockings, Backpack Expanders,
  and other tools that the GC handles through `CMsgUseItem`.
- **Unbox** — supply a key ID and a case ID. A key ID of `0` sends the keyless-case form.
- **Crafting.** Right-click a backpack item for its action menu, or use the crafting presets
  in ACTIONS: smelt 2 same-class weapons to Scrap (recipe 3), combine 3 Scrap to Reclaimed
  (4), 3 Reclaimed to Refined (5), fabricate a hat from 3 Refined (6) or 4 Refined + a class
  token (10). **AUTO REFINED** converts as many craftable weapons as possible through all
  three metal tiers, tier by tier with a refresh and verification after each.
- **Painting.** Right-click a paintable item for a **PAINT WITH** submenu, or right-click a
  paint can and then click the target. Paint cans send the legacy 16-byte `MsgGCPaintItem_t`
  and only target items whose schema has `capabilities.paintable`. War paints are *transformed*,
  not applied: right-click one for **TRANSFORM INTO** and pick a weapon definition. The GC
  consumes the war paint and creates a new Decorated Weapon, which the refresh diff verifies.
- **Tags.** Right-click an item for **NAME WITH** / **DESCRIBE WITH** using your Name Tags
  (def 5020) and Description Tags (def 5044), or right-click the tag and then the target.
  The wire message always sends `m_bDescription = false`, exactly like the game client; the
  GC identifies the tag type from the tool's defindex.
- **Craft** (wildcard recipe `-2` by default), **trade-up**, **delete**, **gift wrap**,
  **deliver gift**, **unwrap gift**, **name item** (consumes a name tag), **remove name**,
  **paint**, **remove attribute**, **set style**, **apply strange part**, **apply
  strangifier/unusualifier**, and **GC backpack sort**.
- **Raw GC packet** — an expert escape hatch behind its own toggle, for actions without a preset
  form. It sends exactly the bytes you give it; there is no validation beyond hex parsing.

The backpack still shows the live and planned inventories. Actions do not use the planner and do
not write layout backups — they send a GC message and then verify the inventory changed.

## Safety

- The editor only writes positions. No craft, delete, trade, open, consume, equip or rename happens
  from dragging items or pressing Apply.
- The GC does not swap: moving onto an occupied slot creates a *duplicate position*. The planner
  routes every move through free slots and rejects colliding plans.
- Item actions are **irreversible** and are never implicit. Every action needs a second click on a
  confirmation that names the item and shows its consequence; the CLI equivalent is a dry run
  until `--apply` is passed.
- A sent packet is not a success — every action is verified against a fresh cache refresh. An
  action is only called OK when its expected signals arrive: either an OK GC reply, or a visible
  before/after difference for actions with no reply. A missing reply, a non-zero code, or an empty
  diff for a consuming action is reported as **unconfirmed**, never as success.
- Trades and equipping are deliberately out of scope: they are not item-action GC packets (they
  need the Steam trade API and a live game server respectively).

## Requirements

- Windows x64
- Steam running and logged in, **TF2 closed**
- Rust toolchain to build (`cargo`), or use the prebuilt exe

## Build

```
cd app
cargo build --release
```

The binary is `app/target/release/tf2-sorter.exe`.

## Run

```
tf2-sorter                      # live: your real backpack, read-only until you Apply
tf2-sorter demo                 # offline: 4,000-item synthetic bag, 80 pages, every quality
tf2-sorter status               # CLI: steamid, items, slots, pages, position conflicts
tf2-sorter backup               # write a backup without changing anything
tf2-sorter undo <file> --apply

tf2-sorter usable               # list items with suggested actions (read-only)
tf2-sorter use <item_id>        # dry run: show the packet for a stocking / expander
tf2-sorter use <item_id> --apply
tf2-sorter unbox <key_id|0> <case_id> [--apply]
tf2-sorter act '{"UseItem":{"item":123}}' [--apply]
```

`act` accepts any `Action` as JSON, so every preset and the raw-packet form are reachable from
the CLI. Without `--apply` it only prints the action, its consequence and the exact packet.

`demo` needs no Steam, no TF2 and no GC session — it exists so the UI can be worked on offline.
Item actions are disabled in demo mode because there is no GC worker to send them through.

## Configuration

| Variable | Meaning |
|---|---|
| `STEAM_API_DLL` | Path to `steam_api64.dll` if the game is not in a standard Steam library |
| `TF_LOCALE_TXT` | Explicit localisation file for item names (defaults to the install's `tf_english.txt`) |

Item definitions (`items_game.txt`), localisation and backpack textures are read from **your own**
game installation. The UI typeface, window icon and paintkit table are embedded in the exe;
only the small caches described above are stored on disk.

Item names are read from `tf_english.txt` even on a non-English install — English ships with every
copy of the game, the schema's canonical names come from it, and TF2 Build only covers Latin glyphs.
If that file is somehow missing, the first `tf_<language>.txt` present is used instead of falling
back to raw `#TF_...` tokens.

## Layout

```
app/src/
  main.rs        CLI + demo fixture
  ui.rs          the egui app: backpack grid, pager, filters, toolbar
  editor.rs      planned layout, selection, sorting, dedupe
  planner.rs     move planning through free slots (property-tested)
  pipeline.rs    schema -> items -> plan
  schema.rs      items_game prefab resolution
  vdf.rs         KeyValues parser
  inventory.rs   inventory model
  session.rs     Steam session + GC connection
  gc.rs          ISteamGameCoordinator FFI (no injection)
  actions.rs     item-action intents, suggestions, before/after verification
  wire.rs        exact GC message framing + response parsing
  proto.rs       GC message structs
  icons.rs       VPK texture lookup + icon cache
  vpk.rs / vtf.rs  VPK index and VTF decoding
  backup.rs      layout backups and undo
  community.rs   optional name/enrichment cache
assets/          TF2 Build typeface (see note below)
```

## Note on assets

`assets/tf2build-fixed.ttf` is Valve's TF2 Build typeface, extracted from the game for UI fidelity. It is
Valve's property, is **not** covered by any licence offered by this project, and is included only so
the UI looks right out of the box. The built exe embeds the font, so the `assets/` folder is
only needed when building from source.

`fix_font.py` documents the glyph repair applied to the shipped font (`tf2build-fixed.ttf`): every
glyph re-emitted through skia-pathops, no stale hinting.

## Building

```
cd app && cargo build --release
cp target/release/tf2-sorter.exe "../TF2 Sorter.exe"
python3 tools/stamp_icon.py "../TF2 Sorter.exe"
```

The last step is not optional for a release: egui sets the window icon at runtime, but Explorer
reads the PE resource, and there is no `rc.exe`/`windres` here. `tools/stamp_icon.py` writes the
icon group into the exe with the Win32 resource API.
