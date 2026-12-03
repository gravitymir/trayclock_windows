//! Погода с Open-Meteo (без ключа). Город или координаты — в trayclock.ini рядом с exe.
//! Фоновый поток обновляет данные раз в 15 минут и сообщает окну через WM_WEATHER.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::System::SystemInformation::GetLocalTime;
use windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::WM_WEATHER;

pub struct Weather {
    pub temp: f64,
    pub feels: f64,
    pub tmin: f64,
    pub tmax: f64,
    pub wind: f64,
    pub humidity: f64,
    pub code: i64,
    pub place: String,
    pub updated: String,
    /// Последнее обновление не удалось — показываем прошлые данные.
    pub stale: bool,
}

pub enum State {
    Loading,
    Ready(Weather),
    Failed(String),
}

pub static STATE: Mutex<State> = Mutex::new(State::Loading);
static REFRESH: AtomicBool = AtomicBool::new(false);
/// Кэш геокодинга: (запрос, широта, долгота, название).
static PLACE: Mutex<Option<(String, f64, f64, String)>> = Mutex::new(None);

const UPDATE_EVERY: Duration = Duration::from_secs(15 * 60);
const RETRY_EVERY: Duration = Duration::from_secs(60);

const DEFAULT_CONFIG: &str = "\
# Настройки trayclock. После правки: правый клик по иконке → «Обновить погоду».

# Город для погоды (ищется через Open-Meteo), например: city = Киев
city =

# Или точные координаты (тогда city — только подпись в окне):
# lat = 50.45
# lon = 30.52
";

pub fn refresh_now() {
    REFRESH.store(true, SeqCst);
}

pub fn config_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("trayclock.ini")))
        .unwrap_or_else(|| PathBuf::from("trayclock.ini"))
}

/// Создаёт файл настроек, если его нет, и возвращает путь.
pub fn ensure_config() -> PathBuf {
    let path = config_path();
    if !path.exists() {
        let _ = std::fs::write(&path, DEFAULT_CONFIG);
    }
    path
}

struct Config {
    city: String,
    lat: Option<f64>,
    lon: Option<f64>,
}

fn load_config() -> Result<Config, String> {
    let path = ensure_config();
    let text = std::fs::read_to_string(&path).map_err(|e| format!("не читается trayclock.ini: {e}"))?;
    let mut cfg = Config { city: String::new(), lat: None, lon: None };
    for line in text.trim_start_matches('\u{feff}').lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        let value = value.trim();
        match key.trim().to_lowercase().as_str() {
            "city" => cfg.city = value.to_string(),
            "lat" => cfg.lat = value.replace(',', ".").parse().ok(),
            "lon" => cfg.lon = value.replace(',', ".").parse().ok(),
            _ => {}
        }
    }
    if cfg.city.is_empty() && (cfg.lat.is_none() || cfg.lon.is_none()) {
        return Err("Укажите город в trayclock.ini".into());
    }
    Ok(cfg)
}

pub fn start(host: isize) {
    std::thread::spawn(move || loop {
        let result = load_config().and_then(|cfg| fetch(&cfg));
        let ok = result.is_ok();
        {
            let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
            match result {
                Ok(w) => *st = State::Ready(w),
                Err(e) => match &mut *st {
                    // Нет сети — оставляем последние данные с пометкой.
                    State::Ready(w) if !e.starts_with("Укажите") => w.stale = true,
                    other => *other = State::Failed(e),
                },
            }
        }
        unsafe {
            PostMessageW(host as HWND, WM_WEATHER, 0, 0);
        }
        let wait = if ok { UPDATE_EVERY } else { RETRY_EVERY };
        let since = Instant::now();
        while since.elapsed() < wait && !REFRESH.swap(false, SeqCst) {
            std::thread::sleep(Duration::from_millis(300));
        }
    });
}

fn get_json(url: &str) -> Result<Value, String> {
    let body = ureq::get(url)
        .timeout(Duration::from_secs(15))
        .call()
        .map_err(|e| format!("нет связи с сервером погоды ({})", short_err(&e.to_string())))?
        .into_string()
        .map_err(|e| format!("ошибка чтения ответа: {e}"))?;
    serde_json::from_str(&body).map_err(|e| format!("непонятный ответ: {e}"))
}

fn short_err(s: &str) -> String {
    s.chars().take(60).collect()
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn locate(cfg: &Config) -> Result<(f64, f64, String), String> {
    if let (Some(lat), Some(lon)) = (cfg.lat, cfg.lon) {
        let name = if cfg.city.is_empty() { format!("{lat:.2}, {lon:.2}") } else { cfg.city.clone() };
        return Ok((lat, lon, name));
    }
    let mut cache = PLACE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((query, lat, lon, name)) = &*cache {
        if *query == cfg.city {
            return Ok((*lat, *lon, name.clone()));
        }
    }
    let v = get_json(&format!(
        "https://geocoding-api.open-meteo.com/v1/search?name={}&count=1&language=ru&format=json",
        urlencode(&cfg.city)
    ))?;
    let r = v["results"].get(0).ok_or_else(|| format!("город «{}» не найден", cfg.city))?;
    let lat = r["latitude"].as_f64().ok_or("нет координат города")?;
    let lon = r["longitude"].as_f64().ok_or("нет координат города")?;
    let name = r["name"].as_str().unwrap_or(&cfg.city).to_string();
    *cache = Some((cfg.city.clone(), lat, lon, name.clone()));
    Ok((lat, lon, name))
}

fn fetch(cfg: &Config) -> Result<Weather, String> {
    let (lat, lon, place) = locate(cfg)?;
    let v = get_json(&format!(
        "https://api.open-meteo.com/v1/forecast?latitude={lat}&longitude={lon}\
         &current=temperature_2m,apparent_temperature,relative_humidity_2m,weather_code,wind_speed_10m\
         &daily=temperature_2m_max,temperature_2m_min&wind_speed_unit=ms&timezone=auto&forecast_days=1"
    ))?;
    let cur = &v["current"];
    let num = |x: &Value, key: &str| x[key].as_f64().ok_or_else(|| format!("в ответе нет {key}"));
    let first = |key: &str| v["daily"][key][0].as_f64().ok_or_else(|| format!("в ответе нет {key}"));

    let mut st = unsafe { std::mem::zeroed() };
    unsafe { GetLocalTime(&mut st) };

    Ok(Weather {
        temp: num(cur, "temperature_2m")?,
        feels: num(cur, "apparent_temperature")?,
        humidity: num(cur, "relative_humidity_2m")?,
        wind: num(cur, "wind_speed_10m")?,
        code: cur["weather_code"].as_i64().unwrap_or(-1),
        tmin: first("temperature_2m_min")?,
        tmax: first("temperature_2m_max")?,
        place,
        updated: format!("{:02}:{:02}", st.wHour, st.wMinute),
        stale: false,
    })
}

/// Температура с настоящим знаком минуса: «−3°».
pub fn deg(t: f64) -> String {
    let r = t.round() as i64;
    if r < 0 { format!("−{}°", -r) } else { format!("{r}°") }
}

/// Код погоды WMO → описание.
pub fn describe(code: i64) -> &'static str {
    match code {
        0 => "Ясно",
        1 => "Преимущественно ясно",
        2 => "Переменная облачность",
        3 => "Пасмурно",
        45 | 48 => "Туман",
        51 | 53 | 55 => "Морось",
        56 | 57 => "Ледяная морось",
        61 => "Небольшой дождь",
        63 => "Дождь",
        65 => "Сильный дождь",
        66 | 67 => "Ледяной дождь",
        71 => "Небольшой снег",
        73 => "Снег",
        75 => "Сильный снег",
        77 => "Снежная крупа",
        80 | 81 => "Ливень",
        82 => "Сильный ливень",
        85 | 86 => "Снегопад",
        95 => "Гроза",
        96 | 99 => "Гроза с градом",
        _ => "—",
    }
}
