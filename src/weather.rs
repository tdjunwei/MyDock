//! Weather for the menu bar and widgets, from Open-Meteo (free, no API key).
//!
//! Only coordinates (forecast) or the city name the user typed (geocoding) are sent; the
//! location itself comes from Windows location services and is used only for the forecast
//! request. All functions here block, so call them off the UI thread.

use std::sync::mpsc;
use std::time::Duration;

use windows::core::{h, HSTRING};
use windows::Devices::Geolocation::{GeolocationAccessStatus, Geolocator};
use windows::Foundation::{TimeSpan, Uri};
use windows::Web::Http::HttpClient;

const FORECAST: &str = "https://api.open-meteo.com/v1/forecast";
const GEOCODE: &str = "https://geocoding-api.open-meteo.com/v1/search";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sky { Clear, PartlyCloudy, Cloudy, Fog, Drizzle, Rain, HeavyRain, Showers, Snow, Thunder }

#[derive(Clone, Debug)]
pub struct Weather {
    pub place: String,          // city name if known, else ""
    pub temp: f32,              // °C now
    pub feels_like: f32,
    pub high: f32, pub low: f32, // today
    pub sky: Sky,
    pub is_day: bool,
    pub humidity: u8,
    pub wind_kmh: f32,
    /// First hour in the next 12 (local "HH:00") where precipitation probability >= 50, if any.
    pub rain_at: Option<String>,
    /// Next 6 hours: ("HH", temp, sky) for a strip in the large widget.
    pub hours: Vec<(String, f32, Sky)>,
}

fn get_string(url: &str) -> windows::core::Result<String> {
    let c = HttpClient::new()?;
    let hd = c.DefaultRequestHeaders()?;
    hd.UserAgent()?.TryParseAdd(h!("MyDock"))?;
    // Open-Meteo answers "gzip, deflate" with deflate, which this stack fails to decode
    // (0x80072F8F); asking for gzip only avoids that.
    hd.AcceptEncoding()?.TryParseAdd(h!("gzip"))?;
    let uri = Uri::CreateUri(&HSTRING::from(url))?;
    Ok(c.GetStringAsync(&uri)?.get()?.to_string())
}

/// Percent-encode a query value (UTF-8 bytes; only RFC 3986 unreserved characters kept).
fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Where the user is: (latitude, longitude) from Windows location, None if unavailable/denied. Blocking (≤ 8 s).
pub fn locate() -> Option<(f64, f64)> {
    // The WinRT calls can stall (e.g. location service starting up), so run them on a helper
    // thread and give up after 8 s.
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(locate_now());
    });
    rx.recv_timeout(Duration::from_secs(8)).ok().flatten()
}

fn locate_now() -> Option<(f64, f64)> {
    if Geolocator::RequestAccessAsync().ok()?.get().ok()? != GeolocationAccessStatus::Allowed {
        return None;
    }
    let g = Geolocator::new().ok()?;
    // Accept a fix up to 30 minutes old; wait at most 7 s for a new one (TimeSpan is in 100 ns).
    let max_age = TimeSpan { Duration: 30 * 60 * 10_000_000 };
    let timeout = TimeSpan { Duration: 7 * 10_000_000 };
    let pos = g.GetGeopositionAsyncWithAgeAndTimeout(max_age, timeout).ok()?.get().ok()?;
    let p = pos.Coordinate().ok()?.Point().ok()?.Position().ok()?;
    if !p.Latitude.is_finite() || !p.Longitude.is_finite() || (p.Latitude == 0.0 && p.Longitude == 0.0) {
        return None;
    }
    Some((p.Latitude, p.Longitude))
}

/// A place by name: (latitude, longitude, display name). Blocking.
pub fn geocode(name: &str, lang: &str) -> Option<(f64, f64, String)> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let lang = if lang.to_ascii_lowercase().starts_with("zh") { "zh" } else { "en" };
    let find = |n: &str| parse_geocode(&get_string(&format!("{GEOCODE}?name={}&count=1&language={lang}", encode(n))).ok()?);
    find(name).or_else(|| {
        // Open-Meteo knows "台北市" but not "台北": retry Chinese names with 市.
        let cjk = name.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c));
        (cjk && !name.ends_with('市')).then(|| find(&format!("{name}市"))).flatten()
    })
}

fn parse_geocode(body: &str) -> Option<(f64, f64, String)> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let r = v.get("results")?.as_array()?.first()?;
    let lat = r.get("latitude")?.as_f64()?;
    let lon = r.get("longitude")?.as_f64()?;
    let name = r.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string();
    Some((lat, lon, name))
}

/// The town at a place found by Windows' location (Open-Meteo has no reverse lookup):
/// BigDataCloud's free client endpoint; only the coordinates are sent. Blocking.
pub fn place_name(lat: f64, lon: f64, lang: &str) -> Option<String> {
    let lang = if lang.to_ascii_lowercase().starts_with("zh") { "zh" } else { "en" };
    let url = format!("https://api.bigdatacloud.net/data/reverse-geocode-client?latitude={lat:.3}&longitude={lon:.3}&localityLanguage={lang}");
    let v: serde_json::Value = serde_json::from_str(&get_string(&url).ok()?).ok()?;
    ["city", "locality", "principalSubdivision"]
        .iter()
        .filter_map(|k| v.get(*k).and_then(|x| x.as_str()))
        .map(str::trim)
        .find(|n| !n.is_empty())
        .map(str::to_string)
}

/// Current weather and forecast for a place. Blocking; call off the UI thread.
pub fn fetch(lat: f64, lon: f64, place: &str) -> Option<Weather> {
    if !lat.is_finite() || !lon.is_finite() {
        return None;
    }
    let url = format!(
        "{FORECAST}?latitude={lat:.4}&longitude={lon:.4}\
         &current=temperature_2m,apparent_temperature,weather_code,is_day,relative_humidity_2m,wind_speed_10m\
         &hourly=precipitation_probability,weather_code,temperature_2m\
         &daily=temperature_2m_max,temperature_2m_min,weather_code&timezone=auto&forecast_days=2"
    );
    parse(&get_string(&url).ok()?, place)
}

/// WMO weather code + time of day -> Sky (exposed for tests).
pub fn sky_of(code: u32) -> Sky {
    match code {
        0 => Sky::Clear,
        1 | 2 => Sky::PartlyCloudy,
        45 | 48 => Sky::Fog,
        51 | 53 | 55 | 56 | 57 => Sky::Drizzle,
        61 | 63 | 66 => Sky::Rain,
        65 | 67 => Sky::HeavyRain,
        80..=82 => Sky::Showers,
        71 | 73 | 75 | 77 | 85 | 86 => Sky::Snow,
        95 | 96 | 99 => Sky::Thunder,
        _ => Sky::Cloudy, // 3 and anything unknown
    }
}

/// Number at `v[key]`, as f32.
fn num(v: &serde_json::Value, key: &str) -> Option<f32> {
    v.get(key)?.as_f64().map(|x| x as f32)
}

/// Element `i` of the array `v[key]`.
fn at(v: &serde_json::Value, key: &str, i: usize) -> Option<f64> {
    v.get(key)?.as_array()?.get(i)?.as_f64()
}

/// "HH" of an ISO local time like "2026-12-02T22:00".
fn hour_of(t: &str) -> Option<&str> {
    let h = t.split('T').nth(1)?.get(0..2)?;
    h.bytes().all(|b| b.is_ascii_digit()).then_some(h)
}

/// Parse an Open-Meteo forecast response.
fn parse(body: &str, place: &str) -> Option<Weather> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let cur = v.get("current")?;
    let code = cur.get("weather_code")?.as_f64()? as u32;
    let temp = num(cur, "temperature_2m")?;
    let feels_like = num(cur, "apparent_temperature").unwrap_or(temp);
    let is_day = cur.get("is_day").and_then(|x| x.as_f64()).map_or(true, |x| x != 0.0);
    let humidity = num(cur, "relative_humidity_2m").unwrap_or(0.0).clamp(0.0, 100.0).round() as u8;
    let wind_kmh = num(cur, "wind_speed_10m").unwrap_or(0.0);

    let daily = v.get("daily");
    let high = daily.and_then(|d| at(d, "temperature_2m_max", 0)).map_or(temp, |x| x as f32);
    let low = daily.and_then(|d| at(d, "temperature_2m_min", 0)).map_or(temp, |x| x as f32);

    // Line the hourly arrays up with the current local hour ("2026-12-02T22:15" -> "...T22:00").
    let mut rain_at = None;
    let mut hours = Vec::new();
    if let Some(hourly) = v.get("hourly") {
        let times: Vec<&str> = hourly.get("time").and_then(|t| t.as_array()).map(|a| a.iter().map(|x| x.as_str().unwrap_or("")).collect()).unwrap_or_default();
        let now = cur.get("time").and_then(|t| t.as_str()).and_then(|t| t.get(0..13)).unwrap_or("");
        if let Some(i) = (!now.is_empty()).then(|| times.iter().position(|t| t.starts_with(now))).flatten() {
            for j in i..(i + 12).min(times.len()) {
                if at(hourly, "precipitation_probability", j).is_some_and(|p| p >= 50.0) {
                    rain_at = hour_of(times[j]).map(|h| format!("{h}:00"));
                    break;
                }
            }
            for j in (i + 1)..(i + 7).min(times.len()) {
                let (Some(h), Some(t), Some(c)) = (hour_of(times[j]), at(hourly, "temperature_2m", j), at(hourly, "weather_code", j)) else { continue };
                hours.push((h.to_string(), t as f32, sky_of(c as u32)));
            }
        }
    }

    Some(Weather { place: place.to_string(), temp, feels_like, high, low, sky: sky_of(code), is_day, humidity, wind_kmh, rain_at, hours })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sky_codes() {
        assert_eq!(sky_of(0), Sky::Clear);
        assert_eq!(sky_of(2), Sky::PartlyCloudy);
        assert_eq!(sky_of(3), Sky::Cloudy);
        assert_eq!(sky_of(48), Sky::Fog);
        assert_eq!(sky_of(55), Sky::Drizzle);
        assert_eq!(sky_of(63), Sky::Rain);
        assert_eq!(sky_of(67), Sky::HeavyRain);
        assert_eq!(sky_of(81), Sky::Showers);
        assert_eq!(sky_of(86), Sky::Snow);
        assert_eq!(sky_of(99), Sky::Thunder);
    }

    #[test]
    fn encodes_utf8() {
        assert_eq!(encode("New York"), "New%20York");
        assert_eq!(encode("台北"), "%E5%8F%B0%E5%8C%97");
    }

    #[test]
    fn parses_sample() {
        let mut time = Vec::new();
        let mut prob = Vec::new();
        for d in ["2026-12-02", "2026-12-03"] {
            for h in 0..24 {
                time.push(format!("\"{d}T{h:02}:00\""));
                prob.push(if d == "2026-12-03" && h == 2 { 70 } else { 10 });
            }
        }
        let codes: Vec<String> = (0..48).map(|i| if i == 23 { "61".into() } else { "3".into() }).collect();
        let temps: Vec<String> = (0..48).map(|i| format!("{}.5", i % 20)).collect();
        let body = format!(
            r#"{{"current":{{"time":"2026-12-02T22:15","temperature_2m":18.4,"apparent_temperature":17.1,"weather_code":2,"is_day":0,"relative_humidity_2m":81,"wind_speed_10m":9.7}},
              "hourly":{{"time":[{}],"precipitation_probability":[{}],"weather_code":[{}],"temperature_2m":[{}]}},
              "daily":{{"time":["2026-12-02","2026-12-03"],"temperature_2m_max":[21.0,20.0],"temperature_2m_min":[15.5,14.0],"weather_code":[3,61]}}}}"#,
            time.join(","),
            prob.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(","),
            codes.join(","),
            temps.join(",")
        );
        let w = parse(&body, "Taipei").expect("parses");
        assert_eq!(w.place, "Taipei");
        assert_eq!(w.sky, Sky::PartlyCloudy);
        assert!(!w.is_day);
        assert_eq!(w.humidity, 81);
        assert_eq!((w.high, w.low), (21.0, 15.5));
        assert_eq!(w.rain_at.as_deref(), Some("02:00"));
        assert_eq!(w.hours.len(), 6);
        assert_eq!(w.hours[0], ("23".to_string(), 3.5, Sky::Rain));
        assert_eq!(w.hours[1].0, "00");

        assert!(parse("{}", "").is_none());
        assert!(parse("not json", "").is_none());
        assert!(parse(r#"{"current":{"weather_code":"x"}}"#, "").is_none());
        // Missing hourly/daily still gives the current conditions.
        let w = parse(r#"{"current":{"temperature_2m":5,"weather_code":71}}"#, "").unwrap();
        assert_eq!((w.sky, w.high, w.rain_at, w.hours.len()), (Sky::Snow, 5.0, None, 0));
    }

    #[test]
    fn parses_geocode() {
        let r = parse_geocode(r#"{"results":[{"name":"臺北市","latitude":25.05,"longitude":121.53}]}"#).unwrap();
        assert_eq!(r, (25.05, 121.53, "臺北市".to_string()));
        assert!(parse_geocode(r#"{"generationtime_ms":0.5}"#).is_none());
    }
}
