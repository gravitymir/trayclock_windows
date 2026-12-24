//! Погода с Open-Meteo (без ключа). Город или координаты — в trayclock.ini рядом с exe.
//! Фоновый поток обновляет данные раз в 15 минут и сообщает окну через WM_WEATHER.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::Value;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::System::Registry::{
    RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RRF_RT_REG_SZ,
};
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

# Прокси для запросов погоды. Пусто — берётся из настроек Windows.
# Можно задать вручную (proxy = http://192.168.1.1:3128)
# или запретить (proxy = none). Учитывается при запуске программы.
# proxy =

# Если иконка оказалась под стрелкой «^», один раз вытащить её на панель задач
# (применяется со следующего входа в Windows). promote = off — не трогать,
# только подсказать. Спрятанную иконку нельзя зажать, поэтому часы там
# открываются лишь через правый клик → «Показать часы».
# promote = on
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

/// Значение ключа из trayclock.ini: None, если ключа нет, он закомментирован или пуст.
pub fn ini_value(key: &str) -> Option<String> {
    let text = std::fs::read_to_string(config_path()).ok()?;
    for line in text.trim_start_matches('\u{feff}').lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let Some((k, value)) = line.split_once('=') else { continue };
        if k.trim().eq_ignore_ascii_case(key) {
            let value = value.trim();
            return if value.is_empty() { None } else { Some(value.to_string()) };
        }
    }
    None
}

/// Прокси, заданный вручную в trayclock.ini.
fn ini_proxy() -> Option<String> {
    ini_value("proxy")
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

const INET_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";

fn reg_dword(name: &str) -> Option<u32> {
    let (sub, val) = (wide(INET_KEY), wide(name));
    let mut data: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            sub.as_ptr(),
            val.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&mut data as *mut u32).cast(),
            &mut size,
        )
    };
    (rc == 0).then_some(data)
}

fn reg_string(name: &str) -> Option<String> {
    let (sub, val) = (wide(INET_KEY), wide(name));
    let mut size: u32 = 0;
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            sub.as_ptr(),
            val.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        )
    };
    if rc != 0 || size == 0 {
        return None;
    }
    let mut buf = vec![0u16; size as usize / 2 + 1];
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            sub.as_ptr(),
            val.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if rc != 0 {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

/// Прокси из системных настроек Windows. ureq, в отличие от браузеров
/// и .NET, сам их не читает, поэтому достаём адрес из реестра руками.
fn system_proxy() -> Option<String> {
    if reg_dword("ProxyEnable")? == 0 {
        return None;
    }
    let raw = reg_string("ProxyServer")?;
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    // Либо "host:port" на все протоколы, либо "http=host:port;https=host:port".
    let addr = if raw.contains('=') {
        let (mut https, mut http) = (None, None);
        for part in raw.split(';') {
            let part = part.trim();
            if let Some(rest) = part.strip_prefix("https=") {
                https = Some(rest.trim().to_string());
            } else if let Some(rest) = part.strip_prefix("http=") {
                http = Some(rest.trim().to_string());
            }
        }
        https.or(http)?
    } else {
        raw.to_string()
    };
    match addr.as_str() {
        "" => None,
        a if a.contains("://") => Some(addr.clone()),
        a => Some(format!("http://{a}")),
    }
}

/// Агент создаётся один раз: сначала смотрим ini, потом системный прокси.
/// `proxy = none` в ini заставляет ходить напрямую.
fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        let mut builder = ureq::AgentBuilder::new();
        let chosen = match ini_proxy() {
            Some(v) if matches!(v.to_lowercase().as_str(), "none" | "off" | "direct" | "-") => None,
            Some(v) if v.contains("://") => Some(v),
            Some(v) => Some(format!("http://{v}")),
            None => system_proxy(),
        };
        if let Some(addr) = chosen {
            if let Ok(proxy) = ureq::Proxy::new(&addr) {
                builder = builder.proxy(proxy);
            }
        }
        builder.build()
    })
}

fn get_json(url: &str) -> Result<Value, String> {
    let body = agent()
        .get(url)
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
