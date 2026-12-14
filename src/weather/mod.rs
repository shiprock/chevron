//! `chevron weather` subcommand.
//!
//! # Design contract
//!
//! This command is invoked potentially every second from tmux `status-right`.
//! The function [`run`] MUST:
//!
//! * Exit 0 on every failure path. Caller reads stdout straight into a status
//!   bar, so any non-zero exit or panic splats onto the user's screen.
//! * Print only the rendered weather line (or an empty string) to stdout. All
//!   diagnostics go to stderr.
//! * Hit the cache first — single-digit milliseconds when fresh. Only touch the
//!   network on miss or stale entry.
//! * Cap every HTTP fetch at 3 seconds. Fall back to the stale cached render
//!   (if any) or the empty string on timeout.
//!
//! # Precedence
//!
//! `CLI flag` > `CHEVRON_WEATHER_*` env var > `[weather]` TOML > built-in default.
//!
//! # No CLIMA_* env vars
//!
//! We deliberately do NOT read `CLIMA_*` — that is one user's private vendored
//! naming. Use the `CHEVRON_WEATHER_*` namespace exclusively.

mod args;
mod cache;
mod format;
mod location;
mod openmeteo;
mod openweather;
mod providers;

use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::{Config, WeatherConfig};

pub use args::Options;

/// Entry point for `chevron weather <flags>`.
///
/// Error-silent: always exits 0 and always prints to stdout exactly one of:
///
/// * a rendered line (e.g. `"Seattle, US \u{f00d} 54\u{b0}F"`)
/// * an empty string
///
/// Errors are reported only on stderr (and only when `CHEVRON_WEATHER_DEBUG=1`).
pub fn run(argv: &[String]) {
    // `--help` / `-h` bypasses everything and prints a manual help string.
    if argv.iter().any(|a| a == "--help" || a == "-h") {
        let _ = crate::output::write(format_args!("{}", args::help_text()));
        return;
    }

    // Parse CLI. Parse errors are not fatal — we fall back to defaults,
    // because splatting a parse error onto the tmux bar is worse than a
    // silent no-op.
    let cli = match args::parse(argv) {
        Ok(opts) => opts,
        Err(e) => {
            debug(&format!("arg parse: {e}"));
            Options::default()
        }
    };

    // Merge CLI > env > TOML > default.
    let cfg = Config::load().weather;
    let opts = merge_options(&cli, &cfg);

    if let Err(e) = run_inner(&opts) {
        debug(&e);
        // Error-silent: empty stdout.
    }
}

fn run_inner(opts: &Options) -> Result<(), String> {
    let cache_path = cache::default_path();
    let load = || {
        cache_path
            .as_deref()
            .and_then(cache::read)
            .unwrap_or_default()
    };
    let now = now_secs();
    let ttl = opts.cache_ttl_secs();
    let cached = load();

    // 1. Resolve location. Explicit coordinates are free; anything else
    //    may run a command or hit the network (IP geolocation), so the
    //    remembered location answers while it is fresh.
    let loc = if opts.lat.is_some() && opts.lon.is_some() {
        location::resolve(opts)?
    } else {
        let source = cache::location_key(opts.location_cmd.as_deref());
        // A city costs a request to a third party, so it is looked up only
        // when asked for and shown, and like the location itself at most
        // once per TTL.
        let (loc, resolved) = auto_location(cached.locations.get(&source), now, ttl, || {
            let loc = location::resolve(opts)?;
            Ok(if opts.reverse_geocode && opts.show_city {
                location::with_city(loc)
            } else {
                loc
            })
        })?;
        if resolved && let Some(path) = &cache_path {
            // Best-effort: remember it for the next invocations.
            let mut entry = load();
            entry.locations.insert(
                source,
                cache::CachedLocation {
                    resolved_at: now,
                    lat: loc.lat,
                    lon: loc.lon,
                    city: loc.city.clone(),
                    country: loc.country.clone(),
                },
            );
            let _ = cache::write(path, &entry);
        }
        loc
    };

    let provider_name = opts.provider.as_str();
    let key = cache::Key::new(provider_name, &loc, opts);

    // 2. Cache lookup. If fresh, write rendered line and return.
    if let Some(hit) = cached.lookup(&key)
        && !hit.is_stale(now, ttl)
    {
        let _ = crate::output::write(format_args!("{}", hit.rendered));
        return Ok(());
    }

    // 3. Cache miss or stale. Try the network.
    let provider = providers::resolve(provider_name, opts.api_key.as_deref())?;
    let fetch_result = provider.fetch(loc.lat, loc.lon, &opts.units);

    match fetch_result {
        Ok(data) => {
            // Merge city from geolocation if the provider didn't supply one.
            let city = data.city.clone().or_else(|| loc.city.clone());
            let country = data.country.clone().or_else(|| loc.country.clone());
            let rendered = format::render_line(&data, city.as_deref(), country.as_deref(), opts);

            // Best-effort cache write.
            if let Some(path) = &cache_path {
                let mut entry = load();
                entry.insert(key, cache::Hit::new(now, rendered.clone()));
                let _ = cache::write(path, &entry);
            }

            let _ = crate::output::write(format_args!("{rendered}"));
            Ok(())
        }
        Err(e) => {
            // Network failed. Fall back to stale cached render if present.
            debug(&format!("provider fetch: {e}"));
            let entry = load();
            if let Some(hit) = entry.lookup(&key) {
                let _ = crate::output::write(format_args!("{}", hit.rendered));
            }
            let _ = e; // explicit: failure is non-fatal and not propagated
            Ok(())
        }
    }
}

/// The location for a run without explicit coordinates, and whether it
/// was resolved on this run. A remembered location younger than `ttl` is reused
/// without calling `resolve` — the status bar runs this every second,
/// and `resolve` may cost a network round trip. When resolution fails
/// (offline), the remembered location, however old, still locates the
/// stale cached render.
fn auto_location(
    cached: Option<&cache::CachedLocation>,
    now: u64,
    ttl: u64,
    resolve: impl FnOnce() -> Result<location::Location, String>,
) -> Result<(location::Location, bool), String> {
    let remembered = |c: &cache::CachedLocation| {
        let loc = location::Location {
            lat: c.lat,
            lon: c.lon,
            city: c.city.clone(),
            country: c.country.clone(),
        };
        (loc, false)
    };
    if let Some(c) = cached
        && cache::fresh(c.resolved_at, now, ttl)
    {
        return Ok(remembered(c));
    }
    match resolve() {
        Ok(loc) => Ok((loc, true)),
        Err(e) => {
            debug(&format!("location: {e}"));
            cached.map(remembered).ok_or(e)
        }
    }
}

/// Merge CLI opts with TOML config. CLI values already contain env overrides
/// via [`args::parse`]; TOML is the bottom layer below those.
fn merge_options(cli: &Options, toml_cfg: &WeatherConfig) -> Options {
    let mut out = cli.clone();

    if out.lat.is_none() {
        out.lat = toml_cfg.lat;
    }
    if out.lon.is_none() {
        out.lon = toml_cfg.lon;
    }
    if out.location_cmd.is_none() {
        out.location_cmd.clone_from(&toml_cfg.location_cmd);
    }
    if out.api_key.is_none() {
        out.api_key.clone_from(&toml_cfg.api_key);
    }
    if out.provider_was_defaulted
        && let Some(p) = &toml_cfg.provider
    {
        out.provider.clone_from(p);
        out.provider_was_defaulted = false;
    }
    if out.units_was_defaulted
        && let Some(u) = &toml_cfg.units
    {
        out.units = args::normalize_units(u);
        out.units_was_defaulted = false;
    }
    if out.cache_ttl_was_defaulted
        && let Some(t) = toml_cfg.cache_ttl
    {
        out.cache_ttl_min = t;
        out.cache_ttl_was_defaulted = false;
    }
    if out.show_city_was_defaulted
        && let Some(v) = toml_cfg.show_city
    {
        out.show_city = v;
        out.show_city_was_defaulted = false;
    }
    if out.show_icon_was_defaulted
        && let Some(v) = toml_cfg.show_icon
    {
        out.show_icon = v;
        out.show_icon_was_defaulted = false;
    }
    if out.use_nerd_font_was_defaulted
        && let Some(v) = toml_cfg.use_nerd_font
    {
        out.use_nerd_font = v;
        out.use_nerd_font_was_defaulted = false;
    }
    if out.reverse_geocode_was_defaulted
        && let Some(v) = toml_cfg.reverse_geocode
    {
        out.reverse_geocode = v;
        out.reverse_geocode_was_defaulted = false;
    }

    out
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn debug(msg: &str) {
    if std::env::var("CHEVRON_WEATHER_DEBUG").ok().as_deref() == Some("1") {
        eprintln!("chevron weather: {msg}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::WeatherConfig;

    #[test]
    fn merge_cli_overrides_toml() {
        let cli = Options {
            units: "imperial".into(),
            units_was_defaulted: false,
            ..Options::default()
        };
        let cfg = WeatherConfig {
            units: Some("metric".into()),
            ..WeatherConfig::default()
        };
        let merged = merge_options(&cli, &cfg);
        assert_eq!(merged.units, "imperial");
    }

    #[test]
    fn merge_normalizes_toml_units_like_cli_and_env() {
        for spelled in ["F", "us", "Imperial"] {
            let cfg = WeatherConfig {
                units: Some(spelled.into()),
                ..WeatherConfig::default()
            };
            assert_eq!(merge_options(&Options::default(), &cfg).units, "imperial");
        }
    }

    fn remembered(resolved_at: u64) -> cache::CachedLocation {
        cache::CachedLocation {
            resolved_at,
            lat: 47.25,
            lon: -122.44,
            city: Some("Tacoma".into()),
            country: Some("US".into()),
        }
    }

    fn elsewhere() -> location::Location {
        location::Location {
            lat: 1.0,
            lon: 2.0,
            city: None,
            country: None,
        }
    }

    #[test]
    fn fresh_remembered_location_skips_resolution() {
        let c = remembered(1_000);
        let (loc, resolved) = auto_location(Some(&c), 1_059, 60, || {
            panic!("a fresh remembered location must not re-resolve")
        })
        .unwrap();
        assert!((loc.lat - 47.25).abs() < 1e-9);
        assert_eq!(loc.city.as_deref(), Some("Tacoma"));
        assert!(!resolved);
    }

    #[test]
    fn stale_or_missing_location_is_resolved_anew() {
        let c = remembered(1_000);
        let (loc, resolved) = auto_location(Some(&c), 1_060, 60, || Ok(elsewhere())).unwrap();
        assert!((loc.lat - 1.0).abs() < 1e-9);
        assert!(resolved);
        let (loc, resolved) = auto_location(None, 5, 60, || Ok(elsewhere())).unwrap();
        assert!((loc.lon - 2.0).abs() < 1e-9);
        assert!(resolved);
    }

    #[test]
    fn failed_resolution_falls_back_to_the_stale_location() {
        let c = remembered(1_000);
        let (loc, resolved) = auto_location(Some(&c), 9_999, 60, || Err("offline".into())).unwrap();
        assert!((loc.lon + 122.44).abs() < 1e-9);
        assert!(!resolved);
        assert!(auto_location(None, 9_999, 60, || Err("offline".into())).is_err());
    }

    #[test]
    fn merge_toml_fills_in_cli_defaults() {
        let cli = Options::default(); // provider_was_defaulted = true
        let cfg = WeatherConfig {
            provider: Some("openweather".into()),
            api_key: Some("k".into()),
            units: Some("metric".into()),
            cache_ttl: Some(30),
            show_city: Some(false),
            show_icon: Some(false),
            use_nerd_font: Some(true),
            lat: Some(1.0),
            lon: Some(2.0),
            location_cmd: Some("cmd".into()),
            reverse_geocode: Some(true),
        };
        let merged = merge_options(&cli, &cfg);
        assert!(merged.reverse_geocode);
        assert_eq!(merged.provider, "openweather");
        assert_eq!(merged.units, "metric");
        assert_eq!(merged.cache_ttl_min, 30);
        assert!(!merged.show_city);
        assert!(!merged.show_icon);
        assert!(merged.use_nerd_font);
        assert!((merged.lat.unwrap() - 1.0).abs() < 1e-9);
        assert!((merged.lon.unwrap() - 2.0).abs() < 1e-9);
        assert_eq!(merged.location_cmd.as_deref(), Some("cmd"));
        assert_eq!(merged.api_key.as_deref(), Some("k"));
    }
}
