//! Weather render cache.
//!
//! The cache file is JSON at `$XDG_CACHE_HOME/chevron/weather.json`, falling back
//! to `~/.cache/chevron/weather.json`. We store one entry per cache key — a tuple
//! of provider, rounded coordinates, units, render flags and visible location
//! labels. Two status bars with different display settings can share the
//! cache without serving each other's rendered lines.
//! The file remembers auto-resolved locations by source, so a fresh cache
//! answers without re-running IP geolocation or the same location command.
//!
//! Why JSON rather than atime on the file: we want to cache the rendered line
//! itself, so a tmux status bar hit is a single read-and-print with no render
//! work. And we want multiple entries per file (per-units, per-provider).

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{Options, location::Location};
use crate::cache::TextCache;

const CACHE: TextCache = TextCache {
    limit: 16 * 1024 * 1024,
};

pub(super) fn fresh(timestamp: u64, now: u64, ttl: u64) -> bool {
    now.checked_sub(timestamp).is_some_and(|age| age < ttl)
}

/// Cache key: stringified so it's a valid JSON object key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Key(String);

impl Key {
    #[must_use]
    pub fn new(provider: &str, loc: &Location, opts: &Options) -> Self {
        // The cached line includes fallback labels from IP geolocation.
        // Explicit coordinates can match that location without its labels.
        let mut key = format!(
            "{provider}:{:.2}:{:.2}:{}:city={},icon={},nerd={}",
            loc.lat, loc.lon, opts.units, opts.show_city, opts.show_icon, opts.use_nerd_font
        );
        if opts.show_city {
            key.push_str(":labels=");
            key.push_str(&serde_json::json!([loc.city, loc.country]).to_string());
        }
        Self(key)
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// One cached rendered line, plus its fetch timestamp.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hit {
    pub fetched_at: u64,
    pub rendered: String,
}

impl Hit {
    #[must_use]
    pub fn new(fetched_at: u64, rendered: String) -> Self {
        Self {
            fetched_at,
            rendered,
        }
    }

    /// Is this entry older than `ttl_secs`?
    #[must_use]
    pub fn is_stale(&self, now: u64, ttl_secs: u64) -> bool {
        !fresh(self.fetched_at, now, ttl_secs)
    }
}

/// The last auto-resolved position for one source.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedLocation {
    pub resolved_at: u64,
    pub lat: f64,
    pub lon: f64,
    #[serde(default)]
    pub city: Option<String>,
    #[serde(default)]
    pub country: Option<String>,
    /// When the city lookup for this position last failed, so it is
    /// retried on a later run instead of waiting out the location's TTL.
    /// `None` once a lookup has answered, even without a city.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub city_failed_at: Option<u64>,
}

/// On-disk cache file contents. Keyed by [`Key::as_str`].
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Entry {
    #[serde(default)]
    pub hits: HashMap<String, Hit>,
    #[serde(default)]
    pub locations: HashMap<String, CachedLocation>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    retries: HashMap<String, Retry>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Retry {
    failed_at: u64,
    delay: u64,
}

pub fn location_key(command: Option<&str>) -> String {
    let Some(command) = command else {
        return "ip".into();
    };
    // Keep command arguments out of the cache file. A change in the
    // standard library's hash algorithm only causes a cache miss.
    let mut hash = DefaultHasher::new();
    command.hash(&mut hash);
    // Old command entries may contain an IP fallback.
    format!("command-v2:{:016x}", hash.finish())
}

impl Entry {
    pub fn backing_off(&self, key: &str, now: u64, ttl: u64) -> bool {
        ttl != 0
            && self
                .retries
                .get(key)
                .is_some_and(|r| fresh(r.failed_at, now, r.delay.min(60)))
    }

    pub fn failed(&mut self, key: &str, now: u64, ttl: u64) {
        if ttl == 0 {
            self.retries.remove(key);
            return;
        }
        let delay = self
            .retries
            .get(key)
            .map_or(5, |r| r.delay.saturating_mul(2).min(60));
        self.retries.insert(
            key.to_owned(),
            Retry {
                failed_at: now,
                delay,
            },
        );
    }

    pub fn resolved(&mut self, source: String, location: CachedLocation) {
        self.retries.remove(&source);
        self.locations.insert(source, location);
    }

    #[must_use]
    pub fn lookup(&self, key: &Key) -> Option<&Hit> {
        self.hits.get(key.as_str())
    }

    pub fn insert(&mut self, key: Key, hit: Hit) {
        self.retries.remove(key.as_str());
        self.hits.insert(key.0, hit);
    }
}

pub fn default_path() -> Option<PathBuf> {
    Some(crate::cache::root()?.join("weather.json"))
}

pub fn read(path: &Path) -> Option<Entry> {
    serde_json::from_str(&CACHE.read(path, None)?).ok()
}

/// Reload after a potentially slow lookup so unrelated entries published
/// during the command or request are preserved.
pub fn update(path: Option<&Path>, change: impl FnOnce(&mut Entry)) {
    if let Some(path) = path {
        let mut entry = read(path).unwrap_or_default();
        change(&mut entry);
        let _ = write(path, &entry);
    }
}

pub fn write(path: &Path, entry: &Entry) -> std::io::Result<()> {
    CACHE.write(path, &serde_json::to_string(entry)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use tempfile::TempDir;

    #[test]
    fn cached_location_reads_entries_without_a_failed_city_lookup() {
        let old: CachedLocation = serde_json::from_str(
            r#"{"resolved_at":1,"lat":47.1,"lon":-122.1,"city":null,"country":"US"}"#,
        )
        .unwrap();
        assert_eq!(old.city_failed_at, None);

        let failed = CachedLocation {
            city_failed_at: Some(5),
            ..old.clone()
        };
        let json = serde_json::to_string(&failed).unwrap();
        let back: CachedLocation = serde_json::from_str(&json).unwrap();
        assert_eq!(back.city_failed_at, Some(5));
        assert!(
            !serde_json::to_string(&old)
                .unwrap()
                .contains("city_failed_at")
        );
    }

    fn location(lat: f64, lon: f64) -> Location {
        Location {
            lat,
            lon,
            city: None,
            country: None,
        }
    }

    #[test]
    fn visible_location_labels_distinguish_rendered_lines() {
        let mut opts = Options::default();
        let plain = location(1.0, 2.0);
        let mut named = plain.clone();
        named.city = Some("Tacoma".into());
        let city = Key::new("openmeteo", &named, &opts);
        assert_ne!(city, Key::new("openmeteo", &plain, &opts));
        named.country = Some("US".into());
        assert_ne!(city, Key::new("openmeteo", &named, &opts));
        opts.show_city = false;
        assert_eq!(
            Key::new("openmeteo", &named, &opts),
            Key::new("openmeteo", &plain, &opts)
        );
    }

    fn key(provider: &str, lat: f64, lon: f64, units: &str) -> Key {
        let opts = Options {
            units: units.into(),
            ..Options::default()
        };
        Key::new(provider, &location(lat, lon), &opts)
    }

    #[test]
    fn key_differs_by_render_flags() {
        let base = Options::default();
        let a = Key::new("openmeteo", &location(1.0, 2.0), &base);
        for other in [
            Options {
                show_city: !base.show_city,
                ..Options::default()
            },
            Options {
                show_icon: !base.show_icon,
                ..Options::default()
            },
            Options {
                use_nerd_font: !base.use_nerd_font,
                ..Options::default()
            },
        ] {
            assert_ne!(a, Key::new("openmeteo", &location(1.0, 2.0), &other));
        }
    }

    #[test]
    fn retry_caps_resets_and_rejects_future_timestamps() {
        let mut entry = Entry::default();
        let key = key("test", 1.0, 2.0, "metric");
        let k = key.as_str();
        for (now, delay) in [(0, 5), (5, 10), (15, 20), (35, 40), (75, 60), (135, 60)] {
            entry.failed(k, now, 900);
            assert!(entry.backing_off(k, now + delay - 1, 900));
            assert!(!entry.backing_off(k, now + delay, 900));
            assert!(!entry.backing_off(k, now, 0));
        }
        assert!(!entry.backing_off(k, 134, 900));
        entry.insert(key.clone(), Hit::new(195, "ok".into()));
        assert!(!entry.backing_off(k, 195, 900));
        entry.failed(k, 196, 900);
        assert!(!entry.backing_off(k, 201, 900));
    }

    #[test]
    fn key_rounds_to_2dp() {
        let a = key("openmeteo", 47.1234, -122.5678, "metric");
        let b = key("openmeteo", 47.1249, -122.5699, "metric");
        // Both round to 47.12, -122.57.
        assert_eq!(a, b);
    }

    #[test]
    fn key_differs_by_provider() {
        let a = key("openmeteo", 1.0, 2.0, "metric");
        let b = key("openweather", 1.0, 2.0, "metric");
        assert_ne!(a, b);
    }

    #[test]
    fn key_differs_by_units() {
        let a = key("openmeteo", 1.0, 2.0, "metric");
        let b = key("openmeteo", 1.0, 2.0, "imperial");
        assert_ne!(a, b);
    }

    #[test]
    fn hit_stale_is_time_based() {
        let h = Hit::new(100, "x".into());
        assert!(h.is_stale(99, 60));
        assert!(!h.is_stale(100, 60));
        assert!(!h.is_stale(159, 60));
        assert!(h.is_stale(160, 60));
        assert!(h.is_stale(1000, 60));
    }

    #[test]
    fn hit_stale_with_ttl_zero_is_always_stale() {
        let h = Hit::new(100, "x".into());
        assert!(h.is_stale(100, 0));
        assert!(h.is_stale(101, 0));
    }

    #[test]
    fn roundtrip_write_read() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("chevron").join("weather.json");

        let mut entry = Entry::default();
        entry.insert(
            key("openmeteo", 47.13, -122.16, "imperial"),
            Hit::new(1_700_000_000, "Seattle 54F".into()),
        );

        write(&path, &entry).unwrap();

        let loaded = read(&path).unwrap();
        let key = key("openmeteo", 47.13, -122.16, "imperial");
        let hit = loaded.lookup(&key).unwrap();
        assert_eq!(hit.rendered, "Seattle 54F");
        assert_eq!(hit.fetched_at, 1_700_000_000);
    }

    #[test]
    fn missing_file_read_is_none() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("does-not-exist.json");
        assert!(read(&path).is_none());
    }

    #[test]
    fn corrupt_file_read_is_none() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("corrupt.json");
        std::fs::write(&path, "not json").unwrap();
        assert!(read(&path).is_none());
    }

    #[test]
    fn entry_lookup_miss_is_none() {
        let entry = Entry::default();
        let key = key("openmeteo", 47.13, -122.16, "imperial");
        assert!(entry.lookup(&key).is_none());
    }

    #[test]
    #[serial]
    fn default_path_prefers_xdg() {
        // Serial: XDG_CACHE_HOME is also read by health::cache::cache_dir;
        // racing across modules could yield false negatives in either.
        // SAFETY: test-only
        unsafe {
            std::env::set_var("XDG_CACHE_HOME", "/tmp/xdg-cache-test-chevron");
        }
        let p = default_path().unwrap();
        assert!(
            p.to_string_lossy()
                .contains("xdg-cache-test-chevron/chevron/weather.json")
        );
        unsafe { std::env::remove_var("XDG_CACHE_HOME") };
    }
}
