//! Community inventory fallback.
//!
//! Some items in a real backpack have no usable entry in `items_game.txt`
//! (removed items, paint cans, event leftovers), and a few defs point at
//! backpack textures Valve never shipped in the textures VPK. The public
//! inventory endpoint covers both:
//!
//!   https://steamcommunity.com/inventory/<steamid64>/440/2?l=english&count=500
//!
//! Assets are joined to `descriptions[]` by `classid`, giving a display name, a
//! type string and an `icon_url` the Steam CDN will serve as a PNG. Results are
//! cached on disk because steamcommunity.com rate-limits anonymous callers.

use anyhow::{Context, Result};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::SystemTime;

/// Windows ships curl.exe, and Steam accepts it on this endpoint even when a Rust
/// HTTP client gets 429. Used as the preferred transport, with ureq as fallback.
fn fetch_with_curl(url: &str, user_agent: &str) -> Result<String> {
    let output = std::process::Command::new("curl.exe")
        .args(["-sS", "-f", "--max-time", "20", "-A", user_agent, url])
        .output()
        .context("running curl.exe")?;
    if !output.status.success() {
        anyhow::bail!("curl.exe HTTP failure");
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[derive(Debug, Clone, Default)]
pub struct Entry {
    pub name: String,
    pub kind: String,
    pub icon_url: String,
    /// Steam's own tags: the same booleans the community inventory page prints. None when
    /// the cache predates this field.
    pub tradable: Option<bool>,
    pub marketable: Option<bool>,
}

#[derive(Debug, Default)]
pub struct Names {
    by_item: HashMap<u64, Entry>,
}

impl Names {
    pub fn get(&self, item_id: u64) -> Option<&Entry> {
        self.by_item.get(&item_id)
    }

    pub fn len(&self) -> usize {
        self.by_item.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_item.is_empty()
    }

    fn cache_path(steam_id: u64) -> PathBuf {
        PathBuf::from(format!("cache/community_{steam_id}.tsv"))
    }

    /// Reuse a recent fetch instead of hammering the endpoint.
    fn load_cache(steam_id: u64) -> Option<Self> {
        let path = Self::cache_path(steam_id);
        let meta = std::fs::metadata(&path).ok()?;
        let age = SystemTime::now()
            .duration_since(meta.modified().ok()?)
            .ok()?
            .as_secs();
        if age > 6 * 3600 {
            return None;
        }
        let text = std::fs::read_to_string(&path).ok()?;

        let mut by_item = HashMap::new();
        for line in text.lines() {
            let mut f = line.split('\t');
            let (Some(id), Some(name), Some(kind)) = (f.next(), f.next(), f.next()) else {
                continue;
            };
            let icon_url = f.next().unwrap_or("").to_string();
            let flag = |v: Option<&str>| match v {
                Some("1") => Some(true),
                Some("0") => Some(false),
                _ => None,
            };
            let tradable = flag(f.next());
            let marketable = flag(f.next());
            if let Ok(id) = id.parse::<u64>() {
                by_item.insert(
                    id,
                    Entry {
                        name: name.to_string(),
                        kind: kind.to_string(),
                        icon_url,
                        tradable,
                        marketable,
                    },
                );
            }
        }
        Some(Names { by_item })
    }

    fn save_cache(&self, steam_id: u64) {
        let _ = std::fs::create_dir_all("cache");
        let mut out = String::with_capacity(self.by_item.len() * 64);
        let flag = |v: Option<bool>| match v {
            Some(true) => "1",
            Some(false) => "0",
            None => "-",
        };
        for (id, e) in &self.by_item {
            out.push_str(&format!(
                "{id}\t{}\t{}\t{}\t{}\t{}\n",
                e.name,
                e.kind,
                e.icon_url,
                flag(e.tradable),
                flag(e.marketable)
            ));
        }
        let _ = std::fs::write(Self::cache_path(steam_id), out);
    }

    pub fn fetch(steam_id: u64) -> Result<Self> {
        if let Some(cached) = Self::load_cache(steam_id) {
            return Ok(cached);
        }
        let fresh = Self::fetch_network(steam_id, 2)?;
        // A private or failed inventory must not poison the cache for six hours.
        if !fresh.by_item.is_empty() {
            fresh.save_cache(steam_id);
        }
        Ok(fresh)
    }

    fn fetch_network(steam_id: u64, attempts: u32) -> Result<Self> {
        // steamcommunity.com 429s aggressively without a browser-ish UA.
        const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                          (KHTML, like Gecko) Chrome/124.0 Safari/537.36";
        // Steam rejects very large counts with HTTP 400 (5000 fails, 500 works).
        // 500 covers even the largest TF2 backpack, and avoids the 429 that larger
        // requests trigger.
        let url =
            format!("https://steamcommunity.com/inventory/{steam_id}/440/2?l=english&count=500");

        let mut last_error = String::new();
        for attempt in 0..attempts {
            // Steam's inventory endpoint returns 429 for ANY non-empty Accept header,
            // and ureq's TLS fingerprint is also treated as a bot on this endpoint.
            // curl.exe (shipped with Windows) is accepted, so try it first.
            if let Ok(body) = fetch_with_curl(&url, UA) {
                return Self::parse(&body);
            }
            match ureq::get(&url)
                .header("User-Agent", UA)
                .header("Accept", "")
                .call()
            {
                Ok(mut resp) => {
                    let body = resp.body_mut().read_to_string()?;
                    return Self::parse(&body);
                }
                Err(e) => {
                    last_error = e.to_string();
                    std::thread::sleep(std::time::Duration::from_secs(2 * (attempt as u64 + 1)));
                }
            }
        }
        anyhow::bail!("GET {url} failed after {attempts} attempts: {last_error}")
    }

    pub fn parse(body: &str) -> Result<Self> {
        let json: serde_json::Value =
            serde_json::from_str(body).context("community inventory is not JSON")?;

        // classid -> entry
        let mut by_class: HashMap<String, Entry> = HashMap::new();
        if let Some(descs) = json.get("descriptions").and_then(|v| v.as_array()) {
            for d in descs {
                let classid = d.get("classid").and_then(|v| v.as_str()).unwrap_or("");
                if classid.is_empty() {
                    continue;
                }
                by_class.insert(
                    classid.to_string(),
                    Entry {
                        name: d
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        kind: d
                            .get("type")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        icon_url: d
                            .get("icon_url")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        tradable: d.get("tradable").and_then(|v| v.as_bool()),
                        marketable: d.get("marketable").and_then(|v| v.as_bool()),
                    },
                );
            }
        }

        let mut by_item = HashMap::new();
        if let Some(assets) = json.get("assets").and_then(|v| v.as_array()) {
            for a in assets {
                let Some(id) = a
                    .get("assetid")
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<u64>().ok())
                else {
                    continue;
                };
                let classid = a.get("classid").and_then(|v| v.as_str()).unwrap_or("");
                if let Some(e) = by_class.get(classid) {
                    by_item.insert(id, e.clone());
                }
            }
        }

        Ok(Names { by_item })
    }
}

/// Steam's economy CDN serves `icon_url` as a PNG at the requested size.
pub fn icon_url_to_cdn(icon_url: &str, size: u32) -> String {
    format!("https://community.cloudflare.steamstatic.com/economy/image/{icon_url}/{size}fx{size}f")
}

/// Map the inventory `type` string onto our coarse item kinds.
pub fn kind_from_type(ty: &str) -> Option<&'static str> {
    let t = ty.to_ascii_lowercase();
    if t.contains("crate") || t.contains("case") {
        Some("crate")
    } else if t.contains("tool") || t.contains("craft item") || t.contains("token") {
        Some("tool")
    } else if t.contains("cosmetic") || t.contains("hat") || t.contains("misc") {
        Some("cosmetic")
    } else if t.contains("weapon") {
        Some("weapon")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{
      "assets": [
        {"assetid": "111", "classid": "900"},
        {"assetid": "222", "classid": "901"}
      ],
      "descriptions": [
        {"classid": "900", "name": "Red Paint", "type": "Tool", "icon_url": "abc123"},
        {"classid": "901", "name": "Summer 2026 Cosmetic Case", "type": "Crate", "icon_url": "def456"}
      ]
    }"#;

    #[test]
    fn joins_assets_to_descriptions() {
        let names = Names::parse(SAMPLE).unwrap();
        assert_eq!(names.len(), 2);
        assert_eq!(names.get(111).unwrap().name, "Red Paint");
        assert_eq!(names.get(222).unwrap().kind, "Crate");
    }

    #[test]
    fn carries_icon_urls() {
        let names = Names::parse(SAMPLE).unwrap();
        assert_eq!(names.get(111).unwrap().icon_url, "abc123");
        assert!(icon_url_to_cdn("abc123", 128).ends_with("/economy/image/abc123/128fx128f"));
    }

    #[test]
    fn maps_types_to_kinds() {
        assert_eq!(kind_from_type("Crate"), Some("crate"));
        assert_eq!(kind_from_type("Cosmetic • Hat"), Some("cosmetic"));
        assert_eq!(kind_from_type("Tool"), Some("tool"));
        assert_eq!(kind_from_type("Weapon • Primary"), Some("weapon"));
        assert_eq!(kind_from_type("Banana"), None);
    }
}
