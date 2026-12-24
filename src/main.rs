//! Иконка в трее: пока левая кнопка мыши зажата на иконке, над панелью задач
//! висит окно со временем, датой, днём недели и погодой. Отпустили — пропало.
//! Правый клик по иконке — меню (обновить погоду, настройки, выход).

#![windows_subsystem = "windows"]

mod autostart;
mod icon;
mod weather;

use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU16, AtomicU32, Ordering::Relaxed};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::SystemInformation::GetLocalTime;
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use weather::State;

pub const WM_TRAY: u32 = WM_APP + 1;
pub const WM_WEATHER: u32 = WM_APP + 2;
const TRAY_ID: u32 = 1;
const TIMER_HOLD: usize = 1;
const TIMER_DEMO_EXIT: usize = 2;
static DEMO: AtomicBool = AtomicBool::new(false);
/// --log: писать события трея в trayclock.log рядом с exe (для отладки).
static LOG: AtomicBool = AtomicBool::new(false);

fn log(msg: &str) {
    use std::io::Write;
    let path = weather::config_path().with_file_name("trayclock.log");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() % 100_000);
        let _ = writeln!(f, "{t:>6} ms  {msg}");
    }
}

const CMD_REFRESH: usize = 1;
const CMD_SETTINGS: usize = 2;
const CMD_EXIT: usize = 3;
const CMD_AUTOSTART: usize = 4;
const CMD_SHOW: usize = 5;

/// Размер окна в логических пикселях (96 dpi).
const POPUP_W: i32 = 370;
const POPUP_H: i32 = 266;
const PAD: i32 = 22;
/// Общий масштаб окна и шрифтов поверх масштаба Windows.
const ZOOM: i32 = 2;

static HOST: AtomicIsize = AtomicIsize::new(0);
static POPUP: AtomicIsize = AtomicIsize::new(0);
static ICON: AtomicIsize = AtomicIsize::new(0);
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
static DPI: AtomicU32 = AtomicU32::new(96);
static HOLD_VK: AtomicU16 = AtomicU16::new(VK_LBUTTON);
static LAST_SECOND: AtomicU16 = AtomicU16::new(u16::MAX);

// Windows 11 присылает WM_LBUTTONDOWN от иконки трея только после отпускания кнопки,
// поэтому удержание ловим сами: низкоуровневый хук мыши + запомненный прямоугольник иконки.
const WM_HOLD: u32 = WM_APP + 3;
const TIMER_RECT: usize = 3;
static HOOKED: AtomicBool = AtomicBool::new(false);
static HOLDING: AtomicBool = AtomicBool::new(false);
static ICON_RECT: [AtomicI32; 4] = [AtomicI32::new(0), AtomicI32::new(0), AtomicI32::new(0), AtomicI32::new(0)];

/// Показ по пункту меню «Показать часы»: окно висит без зажатой кнопки, пока не щёлкнут мимо.
/// Нужен, потому что спрятанную под «^» иконку зажать нельзя (см. refresh_icon_rect).
const TIMER_STICKY_EXIT: usize = 4;
static STICKY: AtomicBool = AtomicBool::new(false);
/// Проверка «иконка под стрелкой?» вскоре после старта: ключ реестра с настройками
/// иконки Explorer заводит только после того, как увидит её, поэтому не сразу.
const TIMER_PROMOTE: usize = 5;
/// Мы сами записали IsPromoted в этот запуск. Explorer применит это при следующем входе,
/// а до тех пор иконка физически остаётся под «^», и верить реестру нельзя.
static PROMOTE_PENDING: AtomicBool = AtomicBool::new(false);

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    r as u32 | (g as u32) << 8 | (b as u32) << 16
}

/// Непрозрачность чёрного фона окна (как rgba(0,0,0,0.75)).
const BG_ALPHA: f32 = 0.75;
/// Радиус скругления углов окна, px при 96 dpi.
const CORNER_RADIUS: i32 = 10;
const FG: u32 = rgb(0xF2, 0xF2, 0xF2);
const DIM: u32 = rgb(0xA8, 0xA8, 0xA8);
const FAINT: u32 = rgb(0x7A, 0x7A, 0x7A);
const LINE: u32 = rgb(0x3A, 0x3A, 0x3A);

fn main() {
    // --autostart on|off: включить/выключить автозапуск и выйти (код 0 — успех).
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--autostart") {
        let on = args.get(i + 1).map_or(true, |v| v != "off");
        std::process::exit(if autostart::set(on) { 0 } else { 1 });
    }
    LOG.store(args.iter().any(|a| a == "--log"), Relaxed);
    unsafe {
        let mutex_name = wide("Local\\trayclock-single-instance");
        let _mutex = CreateMutexW(null(), 0, mutex_name.as_ptr());
        if GetLastError() == ERROR_ALREADY_EXISTS {
            return;
        }
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

        let hinst = GetModuleHandleW(null());
        let class = wide("TrayClock");
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: null_mut(),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: class.as_ptr(),
            hIconSm: null_mut(),
        };
        RegisterClassExW(&wc);

        // Невидимое окно-хозяин: получает сообщения от иконки и TaskbarCreated.
        let title = wide("Часы и погода");
        let host = CreateWindowExW(
            0, class.as_ptr(), title.as_ptr(), WS_POPUP,
            0, 0, 0, 0, null_mut(), null_mut(), hinst, null(),
        );
        // Само всплывающее окно: не берёт фокус, поверх всего, без кнопки в панели задач.
        let popup = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_LAYERED,
            class.as_ptr(), title.as_ptr(), WS_POPUP,
            0, 0, 0, 0, null_mut(), null_mut(), hinst, null(),
        );
        if host.is_null() || popup.is_null() {
            return;
        }
        HOST.store(host as isize, Relaxed);
        POPUP.store(popup as isize, Relaxed);

        let round = DWMWCP_ROUND;
        DwmSetWindowAttribute(popup, DWMWA_WINDOW_CORNER_PREFERENCE as _, &round as *const _ as _, 4);
        let dark: BOOL = 1;
        DwmSetWindowAttribute(popup, DWMWA_USE_IMMERSIVE_DARK_MODE as _, &dark as *const _ as _, 4);
        enable_blur(popup);

        let tb = wide("TaskbarCreated");
        TASKBAR_CREATED.store(RegisterWindowMessageW(tb.as_ptr()), Relaxed);
        ICON.store(icon::make_clock_icon() as isize, Relaxed);
        add_tray(host);
        weather::start(host as isize);

        refresh_icon_rect();
        SetTimer(host, TIMER_RECT, 2000, None);
        SetTimer(host, TIMER_PROMOTE, 4000, None);
        let hook = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), hinst, 0);
        HOOKED.store(!hook.is_null(), Relaxed);

        // --demo: показать окно на 10 секунд без зажатой кнопки (для проверки вида).
        if std::env::args().any(|a| a == "--demo") {
            DEMO.store(true, Relaxed);
            let mut pt: POINT = zeroed();
            GetCursorPos(&mut pt);
            show_popup(pt);
            SetTimer(host, TIMER_DEMO_EXIT, 10_000, None);
        }

        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Размытие того, что под окном (как у меню Windows 11). Делается через недокументированную
/// SetWindowCompositionAttribute из user32; если её нет — окно остаётся просто полупрозрачным.
unsafe fn enable_blur(hwnd: HWND) {
    #[repr(C)]
    struct AccentPolicy {
        state: u32,
        flags: u32,
        gradient: u32,
        animation: u32,
    }
    #[repr(C)]
    struct CompositionData {
        attribute: u32,
        data: *mut core::ffi::c_void,
        size: usize,
    }
    type SetWca = unsafe extern "system" fn(HWND, *mut CompositionData) -> BOOL;
    const WCA_ACCENT_POLICY: u32 = 19;
    const ACCENT_ENABLE_BLURBEHIND: u32 = 3;

    let user32 = GetModuleHandleW(wide("user32.dll").as_ptr());
    let Some(f) = windows_sys::Win32::System::LibraryLoader::GetProcAddress(
        user32, b"SetWindowCompositionAttribute\0".as_ptr(),
    ) else {
        return;
    };
    let set: SetWca = std::mem::transmute(f);
    // Тон даёт сам рисунок окна (чёрный с BG_ALPHA), поэтому подкраска размытия прозрачная.
    let mut accent = AccentPolicy { state: ACCENT_ENABLE_BLURBEHIND, flags: 0, gradient: 0, animation: 0 };
    let mut data = CompositionData {
        attribute: WCA_ACCENT_POLICY,
        data: &mut accent as *mut _ as _,
        size: size_of::<AccentPolicy>(),
    };
    set(hwnd, &mut data);
}

unsafe fn tray_data(host: HWND) -> NOTIFYICONDATAW {
    let mut nid: NOTIFYICONDATAW = zeroed();
    nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = host;
    nid.uID = TRAY_ID;
    nid
}

unsafe fn add_tray(host: HWND) {
    let mut nid = tray_data(host);
    // NIF_TIP без NIF_SHOWTIP: имя видно в настройках панели задач,
    // но всплывающая подсказка не мешает, пока кнопка зажата.
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY;
    nid.hIcon = ICON.load(Relaxed) as HICON;
    for (dst, src) in nid.szTip.iter_mut().zip("Часы и погода".encode_utf16()) {
        *dst = src;
    }
    Shell_NotifyIconW(NIM_ADD, &nid);
    nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
    Shell_NotifyIconW(NIM_SETVERSION, &nid);
}

unsafe fn remove_tray(host: HWND) {
    let nid = tray_data(host);
    Shell_NotifyIconW(NIM_DELETE, &nid);
}

/// Копирует строку в поле фиксированной длины, обрезая по границе и оставляя место под ноль.
fn fill(dst: &mut [u16], s: &str) {
    let mut n = 0;
    for c in s.encode_utf16().take(dst.len() - 1) {
        dst[n] = c;
        n += 1;
    }
    dst[n] = 0;
}

/// Всплывающая подсказка от иконки (в Windows 11 показывается как уведомление,
/// поэтому может быть не видна при включённом «Не беспокоить»).
unsafe fn balloon(host: HWND, title: &str, text: &str) {
    let mut nid = tray_data(host);
    nid.uFlags = NIF_INFO;
    nid.dwInfoFlags = NIIF_INFO;
    fill(&mut nid.szInfoTitle, title);
    fill(&mut nid.szInfo, text);
    Shell_NotifyIconW(NIM_MODIFY, &nid);
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY => {
            // NOTIFYICON_VERSION_4: событие в LOWORD(lParam), точка привязки в wParam.
            let anchor = POINT {
                x: (wp & 0xFFFF) as i16 as i32,
                y: ((wp >> 16) & 0xFFFF) as i16 as i32,
            };
            if LOG.load(Relaxed) {
                let held = GetAsyncKeyState(HOLD_VK.load(Relaxed) as i32) as u16 & 0x8000 != 0;
                log(&format!("tray event 0x{:04X} held={held}", lp & 0xFFFF));
            }
            let hooked = HOOKED.load(Relaxed);
            match (lp & 0xFFFF) as u32 {
                // Без хука — запасной путь (сработает, только если Windows пришлёт нажатие вовремя).
                WM_LBUTTONDOWN if !hooked => show_popup(anchor),
                WM_LBUTTONUP if !hooked => hide_popup(),
                // Курсор над иконкой — уточняем, где она сейчас.
                WM_MOUSEMOVE | NIN_POPUPOPEN => refresh_icon_rect(),
                WM_CONTEXTMENU => {
                    hide_popup();
                    show_menu(hwnd);
                }
                _ => {}
            }
            0
        }
        WM_TIMER if wp == TIMER_HOLD => {
            let vk = HOLD_VK.load(Relaxed) as i32;
            let released = if HOOKED.load(Relaxed) {
                !HOLDING.load(Relaxed)
            } else {
                GetAsyncKeyState(vk) as u16 & 0x8000 == 0
            };
            if !DEMO.load(Relaxed) && !STICKY.load(Relaxed) && released {
                hide_popup();
            } else {
                let mut st: SYSTEMTIME = zeroed();
                GetLocalTime(&mut st);
                if st.wMinute != LAST_SECOND.load(Relaxed) {
                    render_popup();
                }
            }
            0
        }
        WM_TIMER if wp == TIMER_RECT => {
            refresh_icon_rect();
            0
        }
        WM_TIMER if wp == TIMER_STICKY_EXIT => {
            hide_popup();
            0
        }
        WM_TIMER if wp == TIMER_PROMOTE => {
            KillTimer(hwnd, TIMER_PROMOTE);
            check_promoted(hwnd);
            0
        }
        WM_HOLD => {
            if LOG.load(Relaxed) {
                log(&format!("hook hold={wp}"));
            }
            if wp == 1 {
                let r = icon_rect();
                show_popup(POINT { x: (r.left + r.right) / 2, y: (r.top + r.bottom) / 2 });
            } else {
                hide_popup();
            }
            0
        }
        WM_TIMER if wp == TIMER_DEMO_EXIT => {
            DestroyWindow(hwnd);
            0
        }
        WM_WEATHER => {
            let popup = POPUP.load(Relaxed) as HWND;
            if IsWindowVisible(popup) != 0 {
                render_popup();
            }
            0
        }
        WM_PAINT => {
            paint(hwnd);
            0
        }
        WM_ERASEBKGND => 1,
        WM_DPICHANGED => 0, // размер и шрифты считаем сами при каждом показе
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_DESTROY => {
            if hwnd as isize == HOST.load(Relaxed) {
                remove_tray(hwnd);
                // Лишняя иконка от всплывающего окна могла остаться от старых версий.
                remove_tray(POPUP.load(Relaxed) as HWND);
                PostQuitMessage(0);
            }
            0
        }
        _ if msg != 0 && msg == TASKBAR_CREATED.load(Relaxed) => {
            // Explorer (пере)создал панель задач — иконку нужно добавить заново.
            // Сообщение получают все окна верхнего уровня, в том числе всплывающее,
            // поэтому добавляем только от окна-хозяина: иначе появится вторая,
            // «немая» иконка (её прямоугольник хук мыши не знает).
            if hwnd as isize == HOST.load(Relaxed) {
                add_tray(hwnd);
                refresh_icon_rect();
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

fn icon_rect() -> RECT {
    let [l, t, r, b] = &ICON_RECT;
    RECT { left: l.load(Relaxed), top: t.load(Relaxed), right: r.load(Relaxed), bottom: b.load(Relaxed) }
}

/// Запоминает, где на экране иконка (пустой прямоугольник, если она спрятана или недоступна).
unsafe fn refresh_icon_rect() {
    let mut id: NOTIFYICONIDENTIFIER = zeroed();
    id.cbSize = size_of::<NOTIFYICONIDENTIFIER>() as u32;
    id.hWnd = HOST.load(Relaxed) as HWND;
    id.uID = TRAY_ID;
    let mut r: RECT = zeroed();
    // Спрятанной под «^» иконке Windows отдаёт прямоугольник самой стрелки:
    // ловить там нажатие нельзя, иначе стрелка перестаёт открывать скрытые значки.
    if Shell_NotifyIconGetRect(&id, &mut r) != S_OK
        || PROMOTE_PENDING.load(Relaxed)
        || icon_promoted() == Some(false)
    {
        r = zeroed();
    }
    for (slot, v) in ICON_RECT.iter().zip([r.left, r.top, r.right, r.bottom]) {
        slot.store(v, Relaxed);
    }
}

/// Подключ HKCU\Control Panel\NotifyIconSettings, где Windows 11 держит настройки нашей
/// иконки: ищем по ExecutablePath, имя подключа — хеш, его не угадать. None — записи нет
/// (Explorer ещё не видел иконку, или это не Windows 11).
fn notify_icon_key() -> Option<Vec<u16>> {
    use windows_sys::Win32::System::Registry::*;
    let exe = std::env::current_exe().ok()?.to_string_lossy().to_lowercase();
    unsafe {
        let mut root: HKEY = null_mut();
        if RegOpenKeyExW(HKEY_CURRENT_USER, wide(NOTIFY_ICON_BASE).as_ptr(), 0, KEY_READ, &mut root) != 0 {
            return None;
        }
        let read_sz = |key: &[u16], value: &str| -> Option<String> {
            let mut buf = [0u16; 1024];
            let mut len = (buf.len() * 2) as u32;
            let ok = RegGetValueW(root, key.as_ptr(), wide(value).as_ptr(), RRF_RT_REG_SZ,
                null_mut(), buf.as_mut_ptr() as _, &mut len) == 0;
            ok.then(|| String::from_utf16_lossy(&buf[..(len as usize / 2).saturating_sub(1)]))
        };
        let mut result = None;
        let mut name = [0u16; 256];
        for i in 0.. {
            let mut n = name.len() as u32;
            if RegEnumKeyExW(root, i, name.as_mut_ptr(), &mut n, null(), null_mut(), null_mut(), null_mut()) != 0 {
                break;
            }
            let sub: Vec<u16> = name[..n as usize].iter().copied().chain(Some(0)).collect();
            if read_sz(&sub, "ExecutablePath").map(|p| p.to_lowercase()).as_deref() == Some(exe.as_str()) {
                result = Some(sub);
                break;
            }
        }
        RegCloseKey(root);
        result
    }
}

const NOTIFY_ICON_BASE: &str = "Control Panel\\NotifyIconSettings";

/// Стоит ли иконка на панели задач (а не под «^»): IsPromoted — 1 на панели,
/// нет значения или 0 — спрятана. None — записи об иконке ещё нет.
fn icon_promoted() -> Option<bool> {
    use windows_sys::Win32::System::Registry::*;
    let sub = notify_icon_key()?;
    unsafe {
        let mut root: HKEY = null_mut();
        if RegOpenKeyExW(HKEY_CURRENT_USER, wide(NOTIFY_ICON_BASE).as_ptr(), 0, KEY_READ, &mut root) != 0 {
            return None;
        }
        let mut v: u32 = 0;
        let mut len = 4u32;
        let got = RegGetValueW(root, sub.as_ptr(), wide("IsPromoted").as_ptr(), RRF_RT_REG_DWORD,
            null_mut(), &mut v as *mut u32 as _, &mut len) == 0;
        RegCloseKey(root);
        Some(got && v != 0)
    }
}

/// Просит Windows держать иконку на панели, а не под «^». Задокументированного способа нет:
/// у Shell_NotifyIcon есть только NIS_HIDDEN (спрятать), обратного флага не существует,
/// поэтому пишем в ту же запись реестра, откуда Explorer это и читает. Применяется при
/// следующем входе в Windows. true — значение записано.
fn promote_icon() -> bool {
    use windows_sys::Win32::System::Registry::*;
    let Some(sub) = notify_icon_key() else { return false };
    unsafe {
        let mut root: HKEY = null_mut();
        if RegOpenKeyExW(HKEY_CURRENT_USER, wide(NOTIFY_ICON_BASE).as_ptr(), 0, KEY_WRITE, &mut root) != 0 {
            return false;
        }
        let one: u32 = 1;
        let ok = RegSetKeyValueW(root, sub.as_ptr(), wide("IsPromoted").as_ptr(), REG_DWORD,
            &one as *const u32 as _, 4) == 0;
        RegCloseKey(root);
        ok
    }
}

/// Отметка «иконку уже вытаскивали»: делаем это один раз, чтобы не возвращать её на панель
/// каждый запуск, если человек сознательно убрал её обратно под «^».
const OWN_KEY: &str = "Software\\trayclock";

fn promote_done() -> bool {
    use windows_sys::Win32::System::Registry::*;
    unsafe {
        let mut v: u32 = 0;
        let mut len = 4u32;
        RegGetValueW(HKEY_CURRENT_USER, wide(OWN_KEY).as_ptr(), wide("PromotedOnce").as_ptr(),
            RRF_RT_REG_DWORD, null_mut(), &mut v as *mut u32 as _, &mut len) == 0 && v != 0
    }
}

fn mark_promote_done() {
    use windows_sys::Win32::System::Registry::*;
    unsafe {
        let mut key: HKEY = null_mut();
        if RegCreateKeyExW(HKEY_CURRENT_USER, wide(OWN_KEY).as_ptr(), 0, null_mut(), 0,
            KEY_WRITE, null_mut(), &mut key, null_mut()) != 0
        {
            return;
        }
        let one: u32 = 1;
        RegSetValueExW(key, wide("PromotedOnce").as_ptr(), 0, REG_DWORD, &one as *const u32 as _, 4);
        RegCloseKey(key);
    }
}

/// Через несколько секунд после старта: если иконка оказалась под «^», один раз просим
/// Windows вытащить её на панель и в любом случае объясняем человеку, что происходит —
/// молча неработающая иконка и была главной неочевидностью.
unsafe fn check_promoted(host: HWND) {
    if icon_promoted() != Some(false) {
        return;
    }
    let allow = weather::ini_value("promote")
        .map_or(true, |v| !matches!(v.to_lowercase().as_str(), "off" | "no" | "false" | "0"));

    if allow && !promote_done() && promote_icon() {
        mark_promote_done();
        // Реестр теперь говорит «на панели», но Explorer применит это только при следующем
        // входе: до тех пор иконка под стрелкой, и её прямоугольник по-прежнему чужой.
        PROMOTE_PENDING.store(true, Relaxed);
        balloon(host, "Иконка часов закреплена",
            "Часы будут стоять прямо на панели задач со следующего входа в Windows. \
             Пока они под «^»: правый клик по иконке → «Показать часы».");
    } else {
        balloon(host, "Часы спрятаны под «^»",
            "Перетащите иконку часов на панель задач — тогда окно открывается по зажатию \
             левой кнопки. Пока она скрыта: правый клик по иконке → «Показать часы».");
    }
}

/// Нажатие основной кнопки на иконке: показываем окно и не отдаём нажатие Explorer
/// (иначе он начнёт перетаскивать иконку). Отпускание после такого нажатия тоже забираем.
unsafe extern "system" fn mouse_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let ms = &*(lp as *const MSLLHOOKSTRUCT);
        let host = HOST.load(Relaxed) as HWND;
        match wp as u32 {
            WM_LBUTTONDOWN => {
                let r = icon_rect();
                let p = ms.pt;
                if r.right > r.left && p.x >= r.left && p.x < r.right && p.y >= r.top && p.y < r.bottom {
                    // Нажали на саму иконку — возвращаемся к обычному показу «пока зажато».
                    STICKY.store(false, Relaxed);
                    HOLDING.store(true, Relaxed);
                    PostMessageW(host, WM_HOLD, 1, 0);
                    return 1;
                }
                // Закреплённый показ убираем щелчком мимо окна, но сам щелчок не съедаем.
                if STICKY.load(Relaxed) {
                    let mut wr: RECT = zeroed();
                    GetWindowRect(POPUP.load(Relaxed) as HWND, &mut wr);
                    if p.x < wr.left || p.x >= wr.right || p.y < wr.top || p.y >= wr.bottom {
                        PostMessageW(host, WM_HOLD, 0, 0);
                    }
                }
            }
            WM_LBUTTONUP => {
                if HOLDING.swap(false, Relaxed) {
                    PostMessageW(host, WM_HOLD, 0, 0);
                    return 1;
                }
            }
            _ => {}
        }
    }
    CallNextHookEx(null_mut(), code, wp, lp)
}

unsafe fn show_popup(fallback: POINT) {
    let host = HOST.load(Relaxed) as HWND;
    let popup = POPUP.load(Relaxed) as HWND;

    let mut id: NOTIFYICONIDENTIFIER = zeroed();
    id.cbSize = size_of::<NOTIFYICONIDENTIFIER>() as u32;
    id.hWnd = host;
    id.uID = TRAY_ID;
    let mut r: RECT = zeroed();
    let anchor = if Shell_NotifyIconGetRect(&id, &mut r) == S_OK {
        POINT { x: (r.left + r.right) / 2, y: (r.top + r.bottom) / 2 }
    } else {
        fallback
    };

    let mon = MonitorFromPoint(anchor, MONITOR_DEFAULTTONEAREST);
    let mut mi: MONITORINFO = zeroed();
    mi.cbSize = size_of::<MONITORINFO>() as u32;
    GetMonitorInfoW(mon, &mut mi);
    let (mut dx, mut dy) = (96u32, 96u32);
    if GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy) != S_OK {
        dx = 96;
    }
    DPI.store(dx, Relaxed);
    let s = |v: i32| v * dx as i32 / 96;
    let z = |v: i32| s(v * ZOOM);

    let (w, h, m) = (z(POPUP_W), z(POPUP_H), s(12));
    let work = mi.rcWork;
    let x = (anchor.x - w / 2).clamp(work.left + m, (work.right - w - m).max(work.left + m));
    let y = if anchor.y > (mi.rcMonitor.top + mi.rcMonitor.bottom) / 2 {
        work.bottom - h - m
    } else {
        work.top + m
    };

    // GetAsyncKeyState смотрит на физические кнопки: при «левше» основная — правая.
    let vk = if GetSystemMetrics(SM_SWAPBUTTON) != 0 { VK_RBUTTON } else { VK_LBUTTON };
    HOLD_VK.store(vk, Relaxed);
    LAST_SECOND.store(u16::MAX, Relaxed);

    SetWindowPos(popup, HWND_TOPMOST, x, y, w, h, SWP_NOACTIVATE);
    render_popup();
    SetWindowPos(popup, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW);
    SetTimer(popup, TIMER_HOLD, 15, None);
}

unsafe fn hide_popup() {
    if LOG.load(Relaxed) {
        log("hide");
    }
    let popup = POPUP.load(Relaxed) as HWND;
    STICKY.store(false, Relaxed);
    KillTimer(HOST.load(Relaxed) as HWND, TIMER_STICKY_EXIT);
    KillTimer(popup, TIMER_HOLD);
    ShowWindow(popup, SW_HIDE);
}

/// Показ по пункту меню: кнопку никто не держит, поэтому окно закрепляем —
/// уходит по щелчку мимо или через четверть минуты.
unsafe fn show_sticky(host: HWND) {
    let r = icon_rect();
    let anchor = if r.right > r.left {
        POINT { x: (r.left + r.right) / 2, y: (r.top + r.bottom) / 2 }
    } else {
        let mut pt: POINT = zeroed();
        GetCursorPos(&mut pt);
        pt
    };
    STICKY.store(true, Relaxed);
    show_popup(anchor);
    SetTimer(host, TIMER_STICKY_EXIT, 15_000, None);
}

unsafe fn show_menu(host: HWND) {
    let menu = CreatePopupMenu();
    let items = [
        (CMD_SHOW, "Показать часы"),
        (0, ""),
        (CMD_REFRESH, "Обновить погоду"),
        (CMD_SETTINGS, "Настройки (trayclock.ini)"),
        (CMD_AUTOSTART, "Запускать при входе в Windows"),
        (0, ""),
        (CMD_EXIT, "Выход"),
    ];
    let autostart_on = autostart::is_enabled();
    for (cmd, text) in items {
        if cmd == 0 {
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
        } else {
            let t = wide(text);
            let checked = if cmd == CMD_AUTOSTART && autostart_on { MF_CHECKED } else { MF_UNCHECKED };
            AppendMenuW(menu, MF_STRING | checked, cmd, t.as_ptr());
        }
    }
    let mut pt: POINT = zeroed();
    GetCursorPos(&mut pt);
    SetForegroundWindow(host);
    let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, 0, host, null());
    PostMessageW(host, WM_NULL, 0, 0);
    DestroyMenu(menu);

    match cmd as usize {
        CMD_SHOW => show_sticky(host),
        CMD_REFRESH => weather::refresh_now(),
        CMD_SETTINGS => {
            let path = weather::ensure_config();
            let file = wide(&path.to_string_lossy());
            let open = wide("open");
            let notepad = wide("notepad.exe");
            if (ShellExecuteW(host, open.as_ptr(), file.as_ptr(), null(), null(), SW_SHOWNORMAL) as isize) <= 32 {
                ShellExecuteW(host, open.as_ptr(), notepad.as_ptr(), file.as_ptr(), null(), SW_SHOWNORMAL);
            }
        }
        CMD_AUTOSTART => {
            autostart::set(!autostart_on);
        }
        CMD_EXIT => {
            DestroyWindow(host);
        }
        _ => {}
    }
}

// ---------- рисование ----------

struct Painter {
    dc: HDC,
    dpi: i32,
    fonts: Vec<HFONT>,
}

impl Painter {
    fn s(&self, v: i32) -> i32 {
        v * ZOOM * self.dpi / 96
    }

    unsafe fn font(&mut self, px: i32, weight: i32, face: &str) -> HFONT {
        let f = wide(face);
        let font = CreateFontW(
            -self.s(px), 0, 0, 0, weight, 0, 0, 0,
            DEFAULT_CHARSET as _, OUT_DEFAULT_PRECIS as _, CLIP_DEFAULT_PRECIS as _,
            ANTIALIASED_QUALITY as _, (DEFAULT_PITCH | FF_DONTCARE) as _, f.as_ptr(),
        );
        self.fonts.push(font);
        font
    }

    unsafe fn width(&self, text: &str, font: HFONT) -> i32 {
        let t: Vec<u16> = text.encode_utf16().collect();
        SelectObject(self.dc, font);
        let mut sz: SIZE = zeroed();
        GetTextExtentPoint32W(self.dc, t.as_ptr(), t.len() as i32, &mut sz);
        sz.cx
    }

    /// Пишет текст; `y` — верх строки (или базовая линия, если включён TA_BASELINE). Возвращает ширину.
    unsafe fn text(&self, x: i32, y: i32, text: &str, font: HFONT, color: u32) -> i32 {
        let t: Vec<u16> = text.encode_utf16().collect();
        SelectObject(self.dc, font);
        SetTextColor(self.dc, color);
        TextOutW(self.dc, x, y, t.as_ptr(), t.len() as i32);
        self.width(text, font)
    }
}

impl Drop for Painter {
    fn drop(&mut self) {
        unsafe {
            for f in self.fonts.drain(..) {
                DeleteObject(f);
            }
        }
    }
}

const WEEKDAYS: [&str; 7] = ["Воскресенье", "Понедельник", "Вторник", "Среда", "Четверг", "Пятница", "Суббота"];
const MONTHS: [&str; 12] = [
    "января", "февраля", "марта", "апреля", "мая", "июня",
    "июля", "августа", "сентября", "октября", "ноября", "декабря",
];

/// 32-битная картинка в памяти, на которой рисует GDI.
struct Canvas {
    dc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u32,
}

impl Canvas {
    unsafe fn new(w: i32, h: i32, fill: u32) -> Canvas {
        let mut bmi: BITMAPINFO = zeroed();
        bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w;
        bmi.bmiHeader.biHeight = -h;
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;
        let mut bits = null_mut();
        let dc = CreateCompatibleDC(null_mut());
        let bmp = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        let old = SelectObject(dc, bmp);
        let c = Canvas { dc, bmp, old, bits: bits as *mut u32 };
        if !c.bits.is_null() {
            std::slice::from_raw_parts_mut(c.bits, (w * h) as usize).fill(fill);
        }
        SetBkMode(dc, TRANSPARENT as _);
        c
    }

    unsafe fn draw(&self, w: i32) {
        let old_font = GetCurrentObject(self.dc, OBJ_FONT as u32);
        let mut p = Painter { dc: self.dc, dpi: DPI.load(Relaxed) as i32, fonts: Vec::new() };
        draw(&mut p, w);
        SelectObject(self.dc, old_font);
        GdiFlush();
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            DeleteObject(self.bmp);
            DeleteDC(self.dc);
        }
    }
}

/// Покрытие скруглённого прямоугольника в точке (для сглаженных углов).
fn corner_cover(x: i32, y: i32, w: i32, h: i32, r: f32) -> f32 {
    let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
    let cx = px.clamp(r, w as f32 - r);
    let cy = py.clamp(r, h as f32 - r);
    let d = ((px - cx).powi(2) + (py - cy).powi(2)).sqrt();
    (r - d + 0.5).clamp(0.0, 1.0)
}

/// Перерисовывает полупрозрачное окно (фон — чёрный с BG_ALPHA, текст непрозрачный).
/// GDI не умеет альфу, поэтому рисуем дважды — на чёрном и на белом — и из разницы
/// получаем, насколько пиксель закрыт текстом.
unsafe fn render_popup() {
    let popup = POPUP.load(Relaxed) as HWND;
    let mut wr: RECT = zeroed();
    GetWindowRect(popup, &mut wr);
    let (w, h) = (wr.right - wr.left, wr.bottom - wr.top);
    if w <= 0 || h <= 0 {
        return;
    }
    let on_black = Canvas::new(w, h, 0xFF00_0000);
    let on_white = Canvas::new(w, h, 0xFFFF_FFFF);
    if on_black.bits.is_null() || on_white.bits.is_null() {
        return;
    }
    on_black.draw(w);
    on_white.draw(w);

    let n = (w * h) as usize;
    let a = std::slice::from_raw_parts_mut(on_black.bits, n);
    let b = std::slice::from_raw_parts(on_white.bits, n);
    let radius = (CORNER_RADIUS * DPI.load(Relaxed) as i32 / 96) as f32;
    for y in 0..h {
        for x in 0..w {
            let i = (y * w + x) as usize;
            let (pa, pb) = (a[i], b[i]);
            // Покрытие текстом k по самому «прозрачному» каналу.
            let diff = (0..3)
                .map(|s| ((pb >> (s * 8)) & 0xFF) as i32 - ((pa >> (s * 8)) & 0xFF) as i32)
                .max()
                .unwrap_or(255)
                .clamp(0, 255);
            let k = 1.0 - diff as f32 / 255.0;
            let alpha = (k + BG_ALPHA * (1.0 - k)) * corner_cover(x, y, w, h, radius);
            let m = corner_cover(x, y, w, h, radius);
            // Цвет на чёрном уже «предумножен»; фон чёрный, поэтому добавлять нечего.
            let ch = |s: u32| ((((pa >> s) & 0xFF) as f32) * m).round() as u32;
            a[i] = ((alpha * 255.0).round() as u32) << 24 | ch(16) << 16 | ch(8) << 8 | ch(0);
        }
    }

    let pos = POINT { x: wr.left, y: wr.top };
    let size = SIZE { cx: w, cy: h };
    let src = POINT { x: 0, y: 0 };
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: 255,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    UpdateLayeredWindow(popup, null_mut(), &pos, &size, on_black.dc, &src, 0, &blend, ULW_ALPHA);
}

unsafe fn paint(hwnd: HWND) {
    // Окно layered: содержимое задаёт render_popup, здесь только подтверждаем отрисовку.
    let mut ps: PAINTSTRUCT = zeroed();
    BeginPaint(hwnd, &mut ps);
    EndPaint(hwnd, &ps);
}

unsafe fn draw(p: &mut Painter, w: i32) {
    let display = "JetBrains Mono";
    let text_face = "JetBrains Mono";
    let pad = p.s(PAD);

    let mut st: SYSTEMTIME = zeroed();
    GetLocalTime(&mut st);
    LAST_SECOND.store(st.wMinute, Relaxed);

    // Всё выравниваем по центру окна; x — левый край строки шириной `width`.
    let cx = |width: i32| (w - width) / 2;

    // Время: крупно часы:минуты, без секунд.
    let f_time = p.font(60, 700, display);
    let hm = format!("{:02}:{:02}", st.wHour, st.wMinute);
    SetTextAlign(p.dc, TA_BASELINE | TA_LEFT);
    p.text(cx(p.width(&hm, f_time)), p.s(80), &hm, f_time, FG);
    SetTextAlign(p.dc, TA_TOP | TA_LEFT);

    let f_day = p.font(20, 700, display);
    let f_date = p.font(16, 700, text_face);
    let f_temp = p.font(36, 700, display);
    let f_main = p.font(15, 700, text_face);
    let f_small = p.font(12, 700, text_face);
    let f_tiny = p.font(11, 700, text_face);

    // Строка по центру.
    let center = |p: &Painter, y: i32, text: &str, font: HFONT, color: u32| {
        p.text(cx(p.width(text, font)), y, text, font, color);
    };

    center(p, p.s(94), WEEKDAYS[st.wDayOfWeek as usize % 7], f_day, FG);
    let date = format!("{} {} {}", st.wDay, MONTHS[(st.wMonth as usize + 11) % 12], st.wYear);
    center(p, p.s(120), &date, f_date, DIM);

    let line = CreateSolidBrush(LINE);
    let sep = RECT { left: pad, top: p.s(152), right: w - pad, bottom: p.s(152) + p.s(1).max(1) };
    FillRect(p.dc, &sep, line);
    DeleteObject(line);

    let state = weather::STATE.lock().unwrap_or_else(|e| e.into_inner());
    match &*state {
        State::Loading => {
            center(p, p.s(168), "Погода загружается…", f_main, DIM);
        }
        State::Failed(err) => {
            center(p, p.s(168), "Погода недоступна", f_main, FG);
            center(p, p.s(192), err, f_small, DIM);
            center(p, p.s(214), "Правый клик по иконке → Настройки", f_tiny, FAINT);
        }
        State::Ready(wx) => {
            // Температура и рядом блок «описание / мин-макс» — центрируем как одно целое.
            let temp = weather::deg(wx.temp);
            let desc = weather::describe(wx.code);
            let range = format!("мин {} · макс {}", weather::deg(wx.tmin), weather::deg(wx.tmax));
            let gap = p.s(14);
            let tw = p.width(&temp, f_temp);
            let bw = p.width(desc, f_main).max(p.width(&range, f_small));
            let x = cx(tw + gap + bw);
            p.text(x, p.s(162), &temp, f_temp, FG);
            p.text(x + tw + gap, p.s(170), desc, f_main, FG);
            p.text(x + tw + gap, p.s(191), &range, f_small, DIM);

            let details = format!(
                "Ощущается {} · ветер {:.0} м/с · влажность {:.0}%",
                weather::deg(wx.feels), wx.wind, wx.humidity
            );
            center(p, p.s(216), &details, f_small, DIM);
            let mut footer = format!("{} · обновлено {}", wx.place, wx.updated);
            if wx.stale {
                footer.push_str(" · нет связи");
            }
            center(p, p.s(238), &footer, f_tiny, FAINT);
        }
    }
}
