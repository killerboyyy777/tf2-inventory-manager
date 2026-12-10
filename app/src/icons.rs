//! Backpack icons, decoded straight out of TF2's own VPK archives.
//!
//! `items_game.txt` gives each def an `image_inventory` path like
//! `backpack/weapons/c_models/c_scattergun`; the matching texture lives at
//! `materials/<path>.vtf` inside `tf2_textures_*.vpk`. Decoded RGBA8 is cached on
//! disk so the second launch is instant.

use crate::vpk::Vpk;
use crate::vtf;
use anyhow::Result;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

pub struct IconStore {
    textures: Option<Vpk>,
    cache_dir: PathBuf,
}

/// TF2's `tf/` directory, derived from the steam_api64.dll path.
pub fn tf_dir() -> Option<PathBuf> {
    let dll = PathBuf::from(crate::dll_path());
    for anc in dll.ancestors() {
        if anc
            .file_name()
            .map(|n| n.eq_ignore_ascii_case("Team Fortress 2"))
            .unwrap_or(false)
        {
            return Some(anc.join("tf"));
        }
    }
    None
}

impl IconStore {
    pub fn new(tf_dir: &Path) -> Self {
        let dir_vpk = tf_dir.join("tf2_textures_dir.vpk");
        let textures = match Vpk::open(&dir_vpk) {
            Ok(v) => {
                eprintln!("[icons] {} entries in {}", v.len(), dir_vpk.display());
                Some(v)
            }
            Err(e) => {
                eprintln!("[icons] unavailable: {e:#}");
                None
            }
        };
        IconStore {
            textures,
            cache_dir: PathBuf::from("cache/icons"),
        }
    }

    pub fn ready(&self) -> bool {
        self.textures.is_some()
    }

    /// Does the textures VPK actually contain this backpack image?
    pub fn has(&self, image_inventory: &str) -> bool {
        match &self.textures {
            Some(v) => v.contains(&format!("materials/{image_inventory}.vtf")),
            None => false,
        }
    }

    /// Load an icon from Steam's economy CDN (defs with no VPK texture).
    /// Keep the icon cache from growing without bound: if it passes `limit` bytes, drop the
    /// oldest files until it is back under. Cheap, runs once when the worker starts.
    pub fn prune(&self, limit: u64) {
        let Ok(entries) = std::fs::read_dir(&self.cache_dir) else {
            return;
        };
        let mut files: Vec<(std::time::SystemTime, u64, std::path::PathBuf)> = entries
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                let meta = e.metadata().ok()?;
                if !meta.is_file() {
                    return None;
                }
                let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
                Some((mtime, meta.len(), e.path()))
            })
            .collect();
        let total: u64 = files.iter().map(|f| f.1).sum();
        if total <= limit {
            return;
        }
        files.sort_by_key(|f| f.0);
        let mut left = total;
        for (_, len, path) in files {
            if left <= limit {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                left = left.saturating_sub(len);
            }
        }
    }


    /// A decal lives in Steam's UGC storage; the Web API resolves the file id to a URL.
    /// Cached per id so a backpack reload does not re-hit the API.
    pub fn load_ugc(&self, ids: &[u64], api_key: Option<&str>) -> Option<(u32, u32, Vec<u8>)> {
        let key = api_key?;
        for id in ids {
            let cache = self.cache_dir.join(format!("ugc_{id:016x}.rgba"));
            if let Some(img) = read_cache(&cache) {
                return Some(img);
            }
            let details = format!(
                "https://api.steampowered.com/ISteamRemoteStorage/GetUGCFileDetails/v1/?key={key}&ugcid={id}&appid=440"
            );
            // Try every candidate id: a failed request or a bad first half must not
            // prevent the second id (or a cached one) from being tried.
            let body = match ureq::get(&details)
                .header("User-Agent", "tf2-inventory-manager")
                .call()
                .and_then(|mut r| r.body_mut().read_to_string())
            {
                Ok(body) => body,
                Err(_) => continue,
            };
            // {"data":{"url":"https://cloud-.../ugc/..."},...}
            let parsed: serde_json::Value = match serde_json::from_str(&body) {
                Ok(parsed) => parsed,
                Err(_) => continue,
            };
            let Some(url) = parsed["data"]["url"].as_str().map(|s| s.to_string()) else {
                continue;
            };
            if !url.starts_with("http") {
                continue;
            }
            let bytes = match ureq::get(&url)
                .header("User-Agent", "tf2-inventory-manager")
                .call()
                .and_then(|mut r| r.body_mut().read_to_vec())
            {
                Ok(bytes) => bytes,
                Err(_) => continue,
            };
            let img = match image::load_from_memory(&bytes) {
                Ok(img) => img.to_rgba8(),
                Err(_) => continue,
            };
            let (w, h) = (img.width(), img.height());
            write_cache(&cache, w, h, img.as_raw());
            return Some((w, h, img.into_raw()));
        }
        None
    }

    pub fn load_url(&self, icon_url: &str, fallback: Option<&str>) -> Option<(u32, u32, Vec<u8>)> {
        let got = self.load_one_url(icon_url, true);
        if got.is_some() {
            return got;
        }
        match fallback {
            // The fallback can be another scrap.tf render; reject its placeholder too.
            Some(alt) => self.load_one_url(alt, true),
            None => None,
        }
    }

    fn load_one_url(&self, icon_url: &str, missing_is_placeholder: bool) -> Option<(u32, u32, Vec<u8>)> {
        let key = url_key(icon_url);
        let cache = self.cache_dir.join(format!("u_{key:016x}.rgba"));
        if let Some(img) = read_cache(&cache) {
            return Some(img);
        }
        // `icon_url` is either a community hash or a ready-made URL (the war paint renders).
        // Running a full URL through the hash->CDN converter produced a mangled address.
        let url = if icon_url.starts_with("http") {
            icon_url.to_string()
        } else {
            crate::community::icon_url_to_cdn(icon_url, 128)
        };
        let mut resp = ureq::get(&url)
            .header(
                "User-Agent",
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                 (KHTML, like Gecko) Chrome/124.0 Safari/537.36",
            )
            .call()
            .ok()?;
        let bytes = resp.body_mut().read_to_vec().ok()?;
        // scrap.tf answers an unknown weapon/paint combo with a ~600 byte "?" icon
        if missing_is_placeholder && bytes.len() < 1500 {
            return None;
        }
        let img = image::load_from_memory(&bytes).ok()?.to_rgba8();
        let (w, h) = img.dimensions();
        let rgba = img.into_raw();
        write_cache(&cache, w, h, &rgba);
        Some((w, h, rgba))
    }

    /// Load an icon by `image_inventory` path. Returns RGBA + dimensions.
    pub fn load(&self, image_inventory: &str) -> Option<(u32, u32, Vec<u8>)> {
        if image_inventory.is_empty() {
            return None;
        }
        let safe = image_inventory.replace('/', "_");
        let cache = self.cache_dir.join(format!("{safe}.rgba"));

        if let Some(img) = read_cache(&cache) {
            return Some(img);
        }

        let vpk = self.textures.as_ref()?;
        let path = format!("materials/{image_inventory}.vtf");
        let data = match vpk.read(&path) {
            Ok(d) => d,
            Err(_) => return None,
        };
        let img = match vtf::decode(&data) {
            Ok(i) => i,
            Err(e) => {
                eprintln!("[icons] decode failed for {path}: {e:#}");
                return None;
            }
        };

        write_cache(&cache, img.width, img.height, &img.rgba);
        Some((img.width, img.height, img.rgba))
    }
}

fn read_cache(path: &Path) -> Option<(u32, u32, Vec<u8>)> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.len() <= 8 {
        return None;
    }
    let w = u32::from_le_bytes(bytes[0..4].try_into().ok()?);
    let h = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
    let px = &bytes[8..];
    if px.len() != (w as usize * h as usize * 4) {
        return None;
    }
    Some((w, h, px.to_vec()))
}

fn write_cache(path: &Path, w: u32, h: u32, rgba: &[u8]) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let mut out = Vec::with_capacity(rgba.len() + 8);
    out.extend_from_slice(&w.to_le_bytes());
    out.extend_from_slice(&h.to_le_bytes());
    out.extend_from_slice(rgba);
    // atomic too: an icon cache truncated by a kill mid-write would be read back as a
    // half image
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, &out).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

/// Stable per-URL cache key, with the top bit set so it can never collide with
/// a defindex.
pub fn url_key(icon_url: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    icon_url.hash(&mut h);
    h.finish() | (1 << 63)
}

pub struct IconRequest {
    pub key: u64,
    pub source: IconSource,
}

/// Where an icon comes from: the game's own VPKs, or Steam's economy CDN for
/// defs Valve never shipped a backpack texture for.
pub enum IconSource {
    Vpk(String),
    /// url, plus a second URL to try when the first is missing or a placeholder
    Url {
        url: String,
        fallback: Option<String>,
    },
    /// a custom item decal: Steam UGC file ids (the two 32-bit halves can be combined either
    /// way round, so both are tried), plus the Web API key needed to resolve them
    Ugc {
        ids: Vec<u64>,
        api_key: Option<String>,
    },
}


/// War paint artwork, keyed by the paint item's defindex.
///
/// Valve ships no backpack texture for war paints - the in-game icon is the paintkit_tool
/// model - and their own inventory serves a pre-rendered image from the economy CDN, keyed
/// by a hash we cannot derive. itempedia.tf publishes the same renders under a predictable
/// path, so a war paint can show its actual pattern instead of an empty cell.
pub fn warpaint_url(defindex: u32) -> String {
    format!("https://itempedia.tf/assets/warpaint/{defindex}.png")
}

/// Worker: decodes icons off the UI thread and streams the pixels back.
pub fn spawn_worker(
    store: Arc<IconStore>,
    rx: std::sync::mpsc::Receiver<IconRequest>,
    tx: Sender<(u64, u32, u32, Vec<u8>)>,
) {
    std::thread::spawn(move || {
        while let Ok(req) = rx.recv() {
            let got = match &req.source {
                IconSource::Vpk(path) => store.load(path),
                IconSource::Url { url, fallback } => {
                    store.load_url(url, fallback.as_deref())
                }
                IconSource::Ugc { ids, api_key } => store.load_ugc(ids, api_key.as_deref()),
            };
            match got {
                Some((w, h, rgba)) => {
                    if tx.send((req.key, w, h, rgba)).is_err() {
                        return;
                    }
                }
                // A zero-sized reply releases the dedup claim so a later frame can retry.
                None => {
                    if tx.send((req.key, 0, 0, Vec::new())).is_err() {
                        return;
                    }
                }
            }
        }
    });
}

/// Deduplicating request set shared with the UI.
#[derive(Default)]
pub struct Requested(pub Mutex<HashMap<u64, ()>>);

impl Requested {
    pub fn claim(&self, key: u64) -> bool {
        let mut map = self.0.lock().unwrap();
        if map.contains_key(&key) {
            false
        } else {
            map.insert(key, ());
            true
        }
    }

    pub fn release(&self, key: u64) {
        let _ = self.0.lock().unwrap().remove(&key);
    }
}
