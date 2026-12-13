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
        now.saturating_sub(self.fetched_at) >= ttl_secs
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
}

/// On-disk cache file contents. Keyed by [`Key::as_str`].
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Entry {
    #[serde(default)]
    pub hits: HashMap<String, Hit>,
    #[serde(default)]
    pub locations: HashMap<String, CachedLocation>,
}

pub fn location_key(command: Option<&str>) -> String {
    let Some(command) = command else {
        return "ip".into();
    };
    // Keep command arguments out of the cache file. A change in the
    // standard library's hash algorithm only causes a cache miss.
    let mut hash = DefaultHasher::new();
    command.hash(&mut hash);
    format!("command:{:016x}", hash.finish())
}

impl Entry {
    #[must_use]
    pub fn lookup(&self, key: &Key) -> Option<&Hit> {
        self.hits.get(key.as_str())
    }

    pub fn insert(&mut self, key: Key, hit: Hit) {
        self.hits.insert(key.0, hit);
    }
}

/// Canonical cache path. Returns `$XDG_CACHE_HOME/chevron/weather.json`, or
/// `$HOME/.cache/chevron/weather.json`, or `./.chevron-weather.json` as a last resort.
#[must_use]
pub fn default_path() -> PathBuf {
    if let Ok(x) = std::env::var("XDG_CACHE_HOME")
        && !x.is_empty()
    {
        return PathBuf::from(x).join("chevron").join("weather.json");
    }
    if let Ok(h) = std::env::var("HOME")
        && !h.is_empty()
    {
        return PathBuf::from(h)
            .join(".cache")
            .join("chevron")
            .join("weather.json");
    }
    PathBuf::from(".chevron-weather.json")
}

/// Read the cache file. Returns `None` if the file doesn't exist or can't be
/// parsed — the caller should treat that as a cache miss, not an error.
#[must_use]
pub fn read(path: &Path) -> Option<Entry> {
    let contents = crate::file_io::read_owned(path, 16 * 1024 * 1024).ok()?;
    serde_json::from_str(&contents).ok()
}

/// Publish a complete cache file with one rename.
/// Errors are non-fatal — caller ignores.
pub fn write(path: &Path, entry: &Entry) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    let json = serde_json::to_string(entry).map_err(|e| format!("serialize: {e}"))?;
    crate::file_io::publish(path, json.as_bytes())
        .map_err(|e| format!("write {}: {e}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use tempfile::TempDir;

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
        let p = default_path();
        assert!(
            p.to_string_lossy()
                .contains("xdg-cache-test-chevron/chevron/weather.json")
        );
        unsafe { std::env::remove_var("XDG_CACHE_HOME") };
    }
}
