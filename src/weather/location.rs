//! Location resolver.
//!
//! Priority (highest first):
//!
//! 1. `opts.lat` + `opts.lon` (from `--lat` / `--lon` or `CHEVRON_WEATHER_LAT` /
//!    `CHEVRON_WEATHER_LON`).
//! 2. `opts.location_cmd` — run under `sh -c`; stdout must be `"lat|lon"`.
//! 3. IP geolocation via ifconfig.co JSON (zero-config default).
//!
//! IP geolocation also returns a best-effort city + country that we stash in
//! [`Location`] so the formatter can show `"Tacoma, US"` for Open-Meteo
//! (which doesn't include geocoding in its response). A location without a
//! city, from a command or from an IP lookup that knows only the country, can
//! be named by [`with_city`] through OpenStreetMap's Nominatim, when the user
//! opts in (`--reverse-geocode`).

use std::time::Duration;

use super::Options;

const HTTP_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_LOCATION_BYTES: usize = 4096;
#[cfg(not(test))]
const LOCATION_CMD_TIMEOUT: Duration = Duration::from_millis(1500);
/// A loaded machine can take over a second just to start a shell.
#[cfg(test)]
const LOCATION_CMD_TIMEOUT: Duration = Duration::from_secs(30);
/// Nominatim's usage policy asks for an identifying User-Agent.
const USER_AGENT: &str = concat!(
    "chevron/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/shiprock/chevron)"
);

#[derive(Debug, Clone)]
pub struct Location {
    pub lat: f64,
    pub lon: f64,
    pub city: Option<String>,
    pub country: Option<String>,
}

pub fn resolve(opts: &Options) -> Result<Location, String> {
    if let (Some(lat), Some(lon)) = (opts.lat, opts.lon) {
        return Ok(Location {
            lat,
            lon,
            city: None,
            country: None,
        });
    }

    if let Some(cmd) = opts.location_cmd.as_deref()
        && let Some((lat, lon)) = run_location_cmd(cmd, LOCATION_CMD_TIMEOUT)
    {
        return Ok(Location {
            lat,
            lon,
            city: None,
            country: None,
        });
    }

    ip_geolocate()
}

/// Parse `"lat|lon"` (the contract for `--location-cmd` stdout).
fn parse_lat_lon(s: &str) -> Option<(f64, f64)> {
    let (l, r) = s.trim().split_once('|')?;
    let lat = l.trim().parse::<f64>().ok()?;
    let lon = r.trim().parse::<f64>().ok()?;
    if lat.is_finite() && lon.is_finite() {
        Some((lat, lon))
    } else {
        None
    }
}

fn run_location_cmd(cmd: &str, timeout: Duration) -> Option<(f64, f64)> {
    let output = crate::process::shell_output(cmd, None, timeout, MAX_LOCATION_BYTES)?;
    parse_lat_lon(&output)
}

fn ip_geolocate() -> Result<Location, String> {
    // ifconfig.co returns JSON when the Accept header asks for it.
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(HTTP_TIMEOUT))
        .build()
        .new_agent();

    let body: serde_json::Value = agent
        .get("https://ifconfig.co/json")
        .header("accept", "application/json")
        .call()
        .map_err(|e| format!("ifconfig.co http: {e}"))?
        .body_mut()
        .read_json()
        .map_err(|e| format!("ifconfig.co json: {e}"))?;

    let lat = body
        .get("latitude")
        .and_then(serde_json::Value::as_f64)
        .ok_or_else(|| String::from("ifconfig.co: missing latitude"))?;
    let lon = body
        .get("longitude")
        .and_then(serde_json::Value::as_f64)
        .ok_or_else(|| String::from("ifconfig.co: missing longitude"))?;

    let city = body
        .get("city")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let country = body
        .get("country_iso")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    Ok(Location {
        lat,
        lon,
        city,
        country,
    })
}

/// Fill in a missing city (and country) by reverse geocoding the
/// coordinates. A failed lookup leaves the location as it was. Callers run
/// this only when the location itself is resolved, which the location cache
/// limits to once per TTL, within Nominatim's one-request-a-second policy.
/// Only coordinates rounded to two decimals (about 1 km) leave the machine:
/// enough to name a town, not to place a house.
///
/// # Errors
///
/// When the lookup itself fails (network, timeout, unreadable answer), so the
/// caller can try again later. An answer without a city is not an error.
pub fn with_city(loc: &mut Location) -> Result<(), String> {
    if loc.city.is_some() {
        return Ok(());
    }
    let (city, country) = reverse_geocode(round_2dp(loc.lat), round_2dp(loc.lon))?;
    loc.city = city;
    if loc.country.is_none() {
        loc.country = country;
    }
    Ok(())
}

fn round_2dp(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn reverse_geocode(lat: f64, lon: f64) -> Result<(Option<String>, Option<String>), String> {
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(HTTP_TIMEOUT))
        .user_agent(USER_AGENT)
        .build()
        .new_agent();

    // zoom=14 (neighbourhood) returns every settlement level in the address;
    // the city level (10) leaves out unincorporated towns, naming only the
    // county.
    let body: serde_json::Value = agent
        .get("https://nominatim.openstreetmap.org/reverse")
        .query("format", "jsonv2")
        .query("lat", lat.to_string())
        .query("lon", lon.to_string())
        .query("zoom", "14")
        .call()
        .map_err(|e| format!("nominatim http: {e}"))?
        .body_mut()
        .read_json()
        .map_err(|e| format!("nominatim json: {e}"))?;

    Ok(parse_reverse(&body))
}

/// The place name and ISO country code from a Nominatim reverse response.
/// The settlement's name is under whichever key fits its size.
fn parse_reverse(body: &serde_json::Value) -> (Option<String>, Option<String>) {
    let Some(address) = body.get("address") else {
        return (None, None);
    };
    let text = |k: &str| {
        address
            .get(k)
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let city = ["city", "town", "village", "hamlet", "municipality"]
        .iter()
        .find_map(|k| text(k));
    let country = text("country_code").map(|c| c.to_ascii_uppercase());
    (city, country)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    fn clear_env() {
        for k in [
            "CHEVRON_WEATHER_LAT",
            "CHEVRON_WEATHER_LON",
            "CHEVRON_WEATHER_LOCATION_CMD",
        ] {
            // SAFETY: test-only
            unsafe { std::env::remove_var(k) };
        }
    }

    #[test]
    fn parses_lat_pipe_lon() {
        assert_eq!(parse_lat_lon("47.13|-122.16"), Some((47.13, -122.16)));
        assert_eq!(parse_lat_lon("  47.13 | -122.16  "), Some((47.13, -122.16)));
    }

    #[test]
    fn location_command_deadline_includes_inherited_stdout() {
        let timeout = Duration::from_millis(1500);
        assert_eq!(run_location_cmd("sleep 3 & printf '1|2'", timeout), None);
    }

    #[test]
    fn reverse_response_names_the_settlement() {
        let body = serde_json::json!({
            "address": {"town": "Bonney Lake", "county": "Pierce County", "country_code": "us"}
        });
        assert_eq!(
            parse_reverse(&body),
            (Some("Bonney Lake".into()), Some("US".into()))
        );
        let body = serde_json::json!({
            "address": {"village": "Wilkeson", "city": "Tacoma", "country_code": "us"}
        });
        assert_eq!(parse_reverse(&body).0.as_deref(), Some("Tacoma"));
    }

    #[test]
    fn reverse_response_without_a_place() {
        assert_eq!(
            parse_reverse(&serde_json::json!({"error": "Unable to geocode"})),
            (None, None)
        );
        let body = serde_json::json!({"address": {"county": "Pierce County", "city": "", "country_code": "us"}});
        assert_eq!(parse_reverse(&body), (None, Some("US".into())));
    }

    #[test]
    fn coordinates_are_rounded_to_about_a_kilometre() {
        assert!((round_2dp(47.134_021) - 47.13).abs() < 1e-9);
        assert!((round_2dp(-122.168_014) - -122.17).abs() < 1e-9);
    }

    #[test]
    fn with_city_keeps_a_known_city_without_a_lookup() {
        let mut loc = Location {
            lat: 0.0,
            lon: 0.0,
            city: Some("Tacoma".into()),
            country: Some("US".into()),
        };
        assert!(with_city(&mut loc).is_ok());
        assert_eq!(loc.city.as_deref(), Some("Tacoma"));
        assert_eq!(loc.country.as_deref(), Some("US"));
    }

    #[test]
    fn rejects_bad_format() {
        assert!(parse_lat_lon("47.13").is_none());
        assert!(parse_lat_lon("47.13,-122.16").is_none());
        assert!(parse_lat_lon("a|b").is_none());
    }

    #[test]
    #[serial]
    fn lat_lon_flags_take_priority() {
        clear_env();
        let opts = Options {
            lat: Some(1.0),
            lon: Some(2.0),
            location_cmd: Some("echo 99|99".into()),
            ..Options::default()
        };
        let loc = resolve(&opts).unwrap();
        assert!((loc.lat - 1.0).abs() < 1e-9);
        assert!((loc.lon - 2.0).abs() < 1e-9);
    }

    #[test]
    #[serial]
    fn location_cmd_used_when_no_lat_lon() {
        clear_env();
        let opts = Options {
            location_cmd: Some("printf '47.5|-122.5'".into()),
            ..Options::default()
        };
        let loc = resolve(&opts).unwrap();
        assert!((loc.lat - 47.5).abs() < 1e-9);
        assert!((loc.lon - -122.5).abs() < 1e-9);
    }

    #[test]
    #[serial]
    fn location_cmd_bad_output_falls_back_to_ip_or_err() {
        clear_env();
        let opts = Options {
            location_cmd: Some("echo not-lat-lon".into()),
            ..Options::default()
        };
        // Expected behavior: cmd fails to parse, falls through to ip_geolocate.
        // We can't reliably assert on network here; just require no panic.
        let _ = resolve(&opts);
    }
}
