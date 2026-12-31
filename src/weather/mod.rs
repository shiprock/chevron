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
    let line = forecast(
        opts,
        cache::default_path().as_deref(),
        now_secs,
        location::resolve,
        |loc| {
            providers::resolve(&opts.provider, opts.api_key.as_deref())?.fetch(
                loc.lat,
                loc.lon,
                &opts.units,
            )
        },
    )?;
    let _ = crate::output::write(format_args!("{line}"));
    Ok(())
}

fn forecast(
    opts: &Options,
    path: Option<&std::path::Path>,
    now: impl Fn() -> u64,
    locate: impl FnMut(Option<&str>) -> Result<location::Location, String>,
    fetch: impl FnOnce(&location::Location) -> Result<providers::WeatherData, String>,
) -> Result<String, String> {
    let cached = path.and_then(cache::read).unwrap_or_default();
    let ttl = opts.cache_ttl_secs();
    let loc = if let (Some(lat), Some(lon)) = (opts.lat, opts.lon) {
        location::Location::coordinates(lat, lon)
    } else {
        auto_location(opts, &cached, path, &now, locate)?
    };

    let key = cache::Key::new(&opts.provider, &loc, opts);
    let hit = cached.lookup(&key);
    let started = now();
    if hit.is_some_and(|h| !h.is_stale(started, ttl))
        || cached.backing_off(key.as_str(), started, ttl)
    {
        return Ok(hit.map(|h| h.rendered.clone()).unwrap_or_default());
    }
    match fetch(&loc) {
        Ok(data) => {
            let city = data.city.as_deref().or(loc.city.as_deref());
            let country = data.country.as_deref().or(loc.country.as_deref());
            let rendered = format::render_line(&data, city, country, opts);
            cache::update(path, |entry| {
                entry.insert(key, cache::Hit::new(started, rendered.clone()));
            });
            Ok(rendered)
        }
        Err(e) => {
            debug(&format!("provider fetch: {e}"));
            let failed_at = now();
            // A concurrent writer may have installed a usable line while we waited.
            let mut entry = path.and_then(cache::read).unwrap_or_default();
            entry.failed(key.as_str(), failed_at, ttl);
            if let Some(path) = path {
                let _ = cache::write(path, &entry);
            }
            Ok(entry
                .lookup(&key)
                .or(hit)
                .map(|h| h.rendered.clone())
                .unwrap_or_default())
        }
    }
}

/// How long after a failed city lookup it is tried again.
const CITY_RETRY_SECS: u64 = 60;

/// Whether to look the city up on this run: for a wanted city, with each newly
/// resolved location, or for a remembered one once its last failed lookup is
/// `CITY_RETRY_SECS` old. A lookup that answered without a city is not
/// repeated until the location itself is resolved again.
fn city_lookup_due(wants_city: bool, resolved: bool, failed_at: Option<u64>, now: u64) -> bool {
    wants_city && (resolved || failed_at.is_some_and(|t| !cache::fresh(t, now, CITY_RETRY_SECS)))
}

/// Prefer a fresh command result, then a fresh IP result. An expired
/// command location remains the first offline fallback even if IP failed
/// more recently. Never renew a timestamp just for using a stale answer.
fn auto_location(
    opts: &Options,
    cached: &cache::Entry,
    path: Option<&std::path::Path>,
    now: impl Fn() -> u64,
    mut locate: impl FnMut(Option<&str>) -> Result<location::Location, String>,
) -> Result<location::Location, String> {
    let ttl = opts.cache_ttl_secs();
    let mut stale = None;
    for command in opts
        .location_cmd
        .as_deref()
        .into_iter()
        .map(Some)
        .chain([None])
    {
        let key = cache::location_key(command);
        let started = now();
        if let Some(c) = cached.locations.get(&key) {
            if cache::fresh(c.resolved_at, started, ttl) {
                return Ok(with_city(opts, path, key, c.clone(), false, started));
            }
            stale.get_or_insert(c);
        }
        if cached.backing_off(&key, started, ttl) {
            continue;
        }
        match locate(command) {
            Ok(loc) => {
                let c = cache::CachedLocation {
                    resolved_at: started,
                    lat: loc.lat,
                    lon: loc.lon,
                    city: loc.city,
                    country: loc.country,
                    city_failed_at: None,
                };
                return Ok(with_city(opts, path, key, c, true, now()));
            }
            Err(e) => {
                debug(&format!("location: {e}"));
                let failed_at = now();
                cache::update(path, |entry| entry.failed(&key, failed_at, ttl));
            }
        }
    }
    let c = stale.ok_or("no cached location available")?;
    Ok(location::Location {
        lat: c.lat,
        lon: c.lon,
        city: c.city.clone(),
        country: c.country.clone(),
    })
}

fn with_city(
    opts: &Options,
    path: Option<&std::path::Path>,
    source: String,
    mut cached: cache::CachedLocation,
    resolved: bool,
    now: u64,
) -> location::Location {
    let mut loc = location::Location {
        lat: cached.lat,
        lon: cached.lon,
        city: cached.city.take(),
        country: cached.country.take(),
    };
    let wants_city = opts.reverse_geocode && opts.show_city && loc.city.is_none();
    let lookup = city_lookup_due(wants_city, resolved, cached.city_failed_at, now);
    if lookup {
        cached.city_failed_at = match location::with_city(&mut loc) {
            Ok(()) => None,
            Err(e) => {
                debug(&format!("reverse geocode: {e}"));
                Some(now)
            }
        };
    }
    if resolved || lookup {
        cached.city.clone_from(&loc.city);
        cached.country.clone_from(&loc.country);
        cache::update(path, |entry| entry.resolved(source, cached));
    }
    loc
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
            city_failed_at: None,
        }
    }

    #[test]
    fn city_is_looked_up_with_each_new_location() {
        assert!(city_lookup_due(true, true, None, 1_000));
        assert!(city_lookup_due(true, true, Some(1_000), 1_000));
        assert!(!city_lookup_due(false, true, None, 1_000));
    }

    #[test]
    fn failed_city_lookup_is_retried_after_the_retry_interval() {
        let failed = 1_000;
        assert!(!city_lookup_due(true, false, Some(failed), failed));
        assert!(!city_lookup_due(
            true,
            false,
            Some(failed),
            failed + CITY_RETRY_SECS - 1
        ));
        assert!(city_lookup_due(
            true,
            false,
            Some(failed),
            failed + CITY_RETRY_SECS
        ));
        // A clock that moved backwards retries rather than waiting it out.
        assert!(city_lookup_due(true, false, Some(failed), failed - 10));
        // Not when the city is no longer wanted.
        assert!(!city_lookup_due(
            false,
            false,
            Some(failed),
            failed + CITY_RETRY_SECS
        ));
    }

    #[test]
    fn answered_city_lookup_waits_for_the_next_location() {
        // An answer without a city leaves no failure to retry.
        assert!(!city_lookup_due(true, false, None, 1_000_000));
    }

    fn command_options() -> Options {
        Options {
            location_cmd: Some("locate".into()),
            ..Options::default()
        }
    }

    #[test]
    fn command_retries_independently_of_a_fresh_ip_result() {
        let opts = command_options();
        let command = cache::location_key(opts.location_cmd.as_deref());
        for recovers in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("weather.json");
            let mut initial = cache::Entry::default();
            // A legacy entry may be an IP result under the command's name.
            initial
                .locations
                .insert(command.replace("command-v2:", "command:"), remembered(0));
            cache::write(&path, &initial).unwrap();
            let mut commands = vec![];
            let mut ips = vec![];
            for second in 0..60 {
                let entry = cache::read(&path).unwrap();
                let loc = auto_location(
                    &opts,
                    &entry,
                    Some(&path),
                    || second,
                    |source| {
                        if source.is_none() {
                            ips.push(second);
                            return Ok(location::Location::coordinates(1.0, 2.0));
                        }
                        commands.push(second);
                        if recovers && second >= 5 {
                            Ok(location::Location::coordinates(3.0, 4.0))
                        } else {
                            Err("command failed".into())
                        }
                    },
                )
                .unwrap();
                let expected = if recovers && second >= 5 { 3.0 } else { 1.0 };
                assert!((loc.lat - expected).abs() < f64::EPSILON);
            }
            assert_eq!(ips, [0]);
            assert_eq!(
                commands,
                if recovers {
                    vec![0, 5]
                } else {
                    vec![0, 5, 15, 35]
                }
            );
            let entry = cache::read(&path).unwrap();
            assert_eq!(entry.locations.contains_key(&command), recovers);
            assert_eq!(entry.locations["ip"].resolved_at, 0);
        }
    }

    #[test]
    fn offline_backoff_keeps_the_original_age_and_prefers_the_command() {
        let opts = command_options();
        let command = cache::location_key(opts.location_cmd.as_deref());
        for prior in 0..=2 {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("weather.json");
            let mut initial = cache::Entry::default();
            if prior >= 1 {
                initial.locations.insert("ip".into(), remembered(20));
            }
            if prior == 2 {
                initial.locations.insert(
                    command.clone(),
                    cache::CachedLocation {
                        city: Some("Seattle".into()),
                        ..remembered(10)
                    },
                );
            }
            cache::write(&path, &initial).unwrap();
            let mut attempts = vec![];
            for second in 0..60 {
                let entry = cache::read(&path).unwrap();
                let result = auto_location(
                    &opts,
                    &entry,
                    Some(&path),
                    || 1000 + second,
                    |source| {
                        attempts.push((second, source.is_some()));
                        Err("offline".into())
                    },
                );
                if prior == 0 {
                    assert!(result.is_err());
                } else {
                    assert_eq!(
                        result.unwrap().city.as_deref(),
                        if prior == 2 {
                            Some("Seattle")
                        } else {
                            Some("Tacoma")
                        }
                    );
                }
            }
            let entry = cache::read(&path).unwrap();
            if prior == 2 {
                assert_eq!(entry.locations[&command].resolved_at, 10);
            }
            assert_eq!(
                attempts,
                [
                    (0, true),
                    (0, false),
                    (5, true),
                    (5, false),
                    (15, true),
                    (15, false),
                    (35, true),
                    (35, false)
                ]
            );
        }
    }

    #[test]
    fn provider_backoff_starts_on_completion_and_zero_ttl_bypasses_it() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("weather.json");
        let mut opts = Options {
            lat: Some(1.0),
            lon: Some(2.0),
            ..command_options()
        };
        let key = cache::Key::new(
            &opts.provider,
            &location::Location::coordinates(1.0, 2.0),
            &opts,
        );
        let mut initial = cache::Entry::default();
        initial.insert(key, cache::Hit::new(0, "offline".into()));
        cache::write(&path, &initial).unwrap();
        let mut attempts = vec![];
        for second in [1000, 1005, 1006, 1007, 1008] {
            if second == 1008 {
                opts.cache_ttl_min = 0;
            }
            let clock = std::cell::Cell::new(second);
            let line = forecast(
                &opts,
                Some(&path),
                || clock.get(),
                |_| panic!("explicit coordinates bypass both resolvers"),
                |_| {
                    attempts.push(second);
                    clock.set(second + 2);
                    Err("offline".into())
                },
            )
            .unwrap();
            assert_eq!(line, "offline");
        }
        assert_eq!(attempts, [1000, 1007, 1008]);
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
