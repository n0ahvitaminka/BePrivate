//! Графический интерфейс на чистом Win32 (windows-sys).
//!
//! Полностью кастомная отрисовка в тёмном bento-стиле: двойная буферизация,
//! учёт DPI, immediate-mode хит-тест по прямоугольникам. Единственный дочерний
//! контрол — поле поиска (EDIT), тёмно окрашенное через WM_CTLCOLOREDIT.
//!
//! Анимации в стиле iOS реализованы вручную поверх GDI: покадровый таймер
//! (~60 fps) запускается только при наличии активных анимаций, в покое гасится.
//! Переходы между страницами — push/pop со слайдом и параллаксом; тумблеры,
//! пилюли статуса, hover-подсветка и появление строк — плавные микро-анимации.

use std::collections::HashMap;
use std::ffi::c_void;
use std::time::Instant;

use windows_sys::core::PCWSTR;
use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::{EM_SETCUEBANNER, WM_MOUSELEAVE};
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::autostart;
use crate::config;
use crate::inject;
use crate::winapi::{self, WindowInfo, WDA_EXCLUDEFROMCAPTURE, WDA_NONE};

// ---- Палитра (COLORREF = 0x00BBGGRR) ------------------------------------

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}
const BG: COLORREF = rgb(0x0E, 0x0E, 0x10);
const CARD: COLORREF = rgb(0x17, 0x17, 0x1B);
const RAISED: COLORREF = rgb(0x1E, 0x1E, 0x24);
const CARD_BORDER: COLORREF = rgb(0x26, 0x26, 0x2E);
const ACCENT: COLORREF = rgb(0x6E, 0x56, 0xF7); // индиго — действия, тумблеры, фокус
const EMERALD: COLORREF = rgb(0x30, 0xD1, 0x58); // изумруд — статус «скрыто / защищено»
const TEXT: COLORREF = rgb(0xFF, 0xFF, 0xFF);
const TEXT_DIM: COLORREF = rgb(0x8E, 0x8E, 0x93);
const TEXT_SOFT: COLORREF = rgb(0xE5, 0xE5, 0xEA);
const TRACK_OFF: COLORREF = rgb(0x2C, 0x2C, 0x32);

const TIMER_TITLE: usize = 1;
const TIMER_ANIM: usize = 2;

// Длительности/параметры анимаций.
const ANIM_INTERVAL_MS: u32 = 8; // ~120 Гц; реальную точность даёт timeBeginPeriod(1)
const TRANSITION_DUR: f32 = 0.30; // слайд страниц, сек
const APPEAR_DUR: f32 = 0.22; // появление одной строки, сек
const APPEAR_STAGGER: f32 = 0.025; // сдвиг между строками, сек
const APPEAR_RISE: i32 = 12; // подъём строки снизу, px @96dpi
// Постоянные времени экспоненциального сглаживания (сек). Кадронезависимо:
// factor = 1 - exp(-dt / tau). Меньше tau — быстрее реакция.
const TAU_HOVER: f32 = 0.06; // hover-подсветка (~120 мс до цели)
const TAU_TOGGLE: f32 = 0.075; // тумблер/пилюли (~180 мс до цели)
const SNAP: f32 = 0.004; // порог «доехали»

// Идентификаторы hover-зон.
const HZ_GEAR: u64 = 1;
const HZ_REFRESH: u64 = 2;
const HZ_BACK: u64 = 3;
const HZ_AUTOSTART: u64 = 4;
const HZ_ROW_DASH: u64 = 1000;
const HZ_ROW_CFG: u64 = 2000;

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Dashboard,
    Settings,
}

impl Page {
    fn index(self) -> usize {
        match self {
            Page::Dashboard => 0,
            Page::Settings => 1,
        }
    }
}

#[derive(Clone, Copy)]
enum Action {
    GotoSettings,
    GotoDashboard,
    Refresh,
    ToggleAutostart,
    ToggleWindow(usize),
    ToggleConfig(usize),
}

struct Transition {
    push: bool, // true: Dashboard→Settings, false: Settings→Dashboard
    start: Instant,
}

struct ConfigRow {
    process: String,
    subtitle: String,
    in_config: bool,
}

struct Fonts {
    title: HFONT,
    subtitle: HFONT,
    row_title: HFONT,
    row_sub: HFONT,
    button: HFONT,
}

struct App {
    hwnd: HWND,
    edit: HWND,
    page: Page,
    dpi: i32,
    scroll: i32,           // прокрутка активной страницы
    saved_scroll: [i32; 2], // сохранённая прокрутка [Dashboard, Settings]
    search: String,
    windows: Vec<WindowInfo>,
    config_rows: Vec<ConfigRow>,
    masked: HashMap<isize, String>, // hwnd -> оригинальный заголовок
    autostart: bool,
    hitboxes: Vec<(RECT, Action, u64)>,
    fonts: Fonts,
    edit_bg: HBRUSH,
    // --- состояние анимаций ---
    anim_active: bool,
    last_frame: Instant,
    transition: Option<Transition>,
    appear_start: Option<Instant>,
    appear_pending: bool,
    autostart_pos: f32,               // 0→1 бегунок тумблера автозапуска
    hover: HashMap<u64, f32>,         // интенсивность hover по зоне
    hover_hot: Option<u64>,           // зона под курсором
    pill_win: HashMap<isize, f32>,    // прогресс пилюли окна (0 показ, 1 скрыто)
    pill_cfg: HashMap<String, f32>,   // прогресс пилюли конфига (0 нет, 1 в списке)
    mouse_tracking: bool,
}

impl App {
    fn s(&self, px: i32) -> i32 {
        px * self.dpi / 96
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn lo(v: isize) -> i32 {
    (v as u32 & 0xFFFF) as i16 as i32
}
fn hi(v: isize) -> i32 {
    ((v as u32 >> 16) & 0xFFFF) as i16 as i32
}

// ---- Easing и интерполяция ----------------------------------------------

fn ease_in_out(t: f32) -> f32 {
    if t < 0.5 {
        4.0 * t * t * t
    } else {
        let f = -2.0 * t + 2.0;
        1.0 - f * f * f / 2.0
    }
}

fn ease_out(t: f32) -> f32 {
    let f = 1.0 - t;
    1.0 - f * f * f
}

fn lerp_color(a: COLORREF, b: COLORREF, t: f32) -> COLORREF {
    let t = t.clamp(0.0, 1.0);
    let mix = |sh: u32| {
        let ca = ((a >> sh) & 0xFF) as f32;
        let cb = ((b >> sh) & 0xFF) as f32;
        (ca + (cb - ca) * t).round() as u32 & 0xFF
    };
    mix(0) | (mix(8) << 8) | (mix(16) << 16)
}

fn make_font(dpi: i32, px: i32, weight: i32, face: &str) -> HFONT {
    let face = wide(face);
    unsafe {
        CreateFontW(
            -(px * dpi / 96),
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            CLEARTYPE_QUALITY as u32,
            (DEFAULT_PITCH as u32) | (FF_DONTCARE as u32),
            face.as_ptr(),
        )
    }
}

// Современное семейство Windows 11 с оптическими размерами. Если недоступно
// (старая ОС), GDI сам подставит ближайшее — «Segoe UI».
const FACE_DISPLAY: &str = "Segoe UI Variable Display"; // крупный текст
const FACE_TEXT: &str = "Segoe UI Variable Text"; // мелкий текст

fn make_fonts(dpi: i32) -> Fonts {
    Fonts {
        title: make_font(dpi, 20, FW_SEMIBOLD as i32, FACE_DISPLAY),
        subtitle: make_font(dpi, 12, FW_NORMAL as i32, FACE_TEXT),
        row_title: make_font(dpi, 14, FW_SEMIBOLD as i32, FACE_TEXT),
        row_sub: make_font(dpi, 12, FW_NORMAL as i32, FACE_TEXT),
        button: make_font(dpi, 12, FW_MEDIUM as i32, FACE_TEXT),
    }
}

impl Fonts {
    unsafe fn destroy(&self) {
        DeleteObject(self.title as HGDIOBJ);
        DeleteObject(self.subtitle as HGDIOBJ);
        DeleteObject(self.row_title as HGDIOBJ);
        DeleteObject(self.row_sub as HGDIOBJ);
        DeleteObject(self.button as HGDIOBJ);
    }
}

// ---- Примитивы отрисовки ------------------------------------------------

fn rect(l: i32, t: i32, r: i32, b: i32) -> RECT {
    RECT {
        left: l,
        top: t,
        right: r,
        bottom: b,
    }
}

fn off(r: &RECT, dx: i32) -> RECT {
    rect(r.left + dx, r.top, r.right + dx, r.bottom)
}

fn pt_in(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

unsafe fn rounded(
    hdc: HDC,
    r: &RECT,
    radius: i32,
    fill: Option<COLORREF>,
    border: Option<(COLORREF, i32)>,
) {
    let brush = match fill {
        Some(c) => CreateSolidBrush(c),
        None => GetStockObject(NULL_BRUSH) as HBRUSH,
    };
    let pen = match border {
        Some((c, w)) => CreatePen(PS_SOLID, w, c),
        None => GetStockObject(NULL_PEN) as HPEN,
    };
    let old_b = SelectObject(hdc, brush as HGDIOBJ);
    let old_p = SelectObject(hdc, pen as HGDIOBJ);
    RoundRect(hdc, r.left, r.top, r.right, r.bottom, radius * 2, radius * 2);
    SelectObject(hdc, old_b);
    SelectObject(hdc, old_p);
    if fill.is_some() {
        DeleteObject(brush as HGDIOBJ);
    }
    if border.is_some() {
        DeleteObject(pen as HGDIOBJ);
    }
}

unsafe fn text(hdc: HDC, s: &str, r: &RECT, color: COLORREF, font: HFONT, format: u32) {
    let mut buf = wide(s);
    let mut rr = *r;
    SelectObject(hdc, font as HGDIOBJ);
    SetTextColor(hdc, color);
    SetBkMode(hdc, TRANSPARENT as i32);
    DrawTextW(hdc, buf.as_mut_ptr(), -1, &mut rr, format);
}

unsafe fn line(hdc: HDC, pen: HPEN, x1: i32, y1: i32, x2: i32, y2: i32) {
    let old = SelectObject(hdc, pen as HGDIOBJ);
    MoveToEx(hdc, x1, y1, std::ptr::null_mut());
    LineTo(hdc, x2, y2);
    SelectObject(hdc, old);
}

/// Затемняет прямоугольник наложением чёрного с заданной альфой (0..255).
unsafe fn dim_rect(hdc: HDC, r: &RECT, alpha: u8) {
    if alpha == 0 || r.right <= r.left || r.bottom <= r.top {
        return;
    }
    let mem = CreateCompatibleDC(hdc);
    let bmp = CreateCompatibleBitmap(hdc, 1, 1);
    let old = SelectObject(mem, bmp as HGDIOBJ);
    let one = rect(0, 0, 1, 1);
    let black = CreateSolidBrush(rgb(0, 0, 0));
    FillRect(mem, &one, black);
    DeleteObject(black as HGDIOBJ);
    let bf = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: alpha,
        AlphaFormat: 0,
    };
    AlphaBlend(
        hdc,
        r.left,
        r.top,
        r.right - r.left,
        r.bottom - r.top,
        mem,
        0,
        0,
        1,
        1,
        bf,
    );
    SelectObject(mem, old);
    DeleteObject(bmp as HGDIOBJ);
    DeleteDC(mem);
}

// ---- Иконки (контурные, рисуем вручную) ---------------------------------

fn stroke(w: i32) -> i32 {
    (w / 14 + 1).max(2)
}

unsafe fn icon_sliders(hdc: HDC, r: &RECT) {
    let w = r.right - r.left;
    let pen = CreatePen(PS_SOLID, stroke(w), TEXT_SOFT);
    let cx = r.left;
    let y1 = r.top + (r.bottom - r.top) * 36 / 100;
    let y2 = r.top + (r.bottom - r.top) * 64 / 100;
    line(hdc, pen, cx + w * 18 / 100, y1, cx + w * 82 / 100, y1);
    line(hdc, pen, cx + w * 18 / 100, y2, cx + w * 82 / 100, y2);
    let old_b = SelectObject(hdc, CreateSolidBrush(BG) as HGDIOBJ);
    let old = SelectObject(hdc, pen as HGDIOBJ);
    let rad = w * 11 / 100;
    let k1x = cx + w * 64 / 100;
    let k2x = cx + w * 34 / 100;
    Ellipse(hdc, k1x - rad, y1 - rad, k1x + rad, y1 + rad);
    Ellipse(hdc, k2x - rad, y2 - rad, k2x + rad, y2 + rad);
    let br = SelectObject(hdc, old_b);
    DeleteObject(br);
    SelectObject(hdc, old);
    DeleteObject(pen as HGDIOBJ);
}

unsafe fn icon_back(hdc: HDC, r: &RECT) {
    let w = r.right - r.left;
    let h = r.bottom - r.top;
    let pen = CreatePen(PS_SOLID, stroke(w), TEXT_SOFT);
    let cy = r.top + h / 2;
    let x0 = r.left + w * 34 / 100;
    let x1 = r.left + w * 68 / 100;
    line(hdc, pen, x0, cy, x1, cy);
    line(hdc, pen, x0, cy, r.left + w * 50 / 100, cy - h * 18 / 100);
    line(hdc, pen, x0, cy, r.left + w * 50 / 100, cy + h * 18 / 100);
    DeleteObject(pen as HGDIOBJ);
}

unsafe fn icon_search(hdc: HDC, r: &RECT) {
    let w = r.right - r.left;
    let h = r.bottom - r.top;
    let pen = CreatePen(PS_SOLID, stroke(w), TEXT_DIM);
    let old_b = SelectObject(hdc, GetStockObject(NULL_BRUSH));
    let old = SelectObject(hdc, pen as HGDIOBJ);
    let rad = (w.min(h) * 32 / 100).max(3);
    let cx = r.left + w * 42 / 100;
    let cy = r.top + h * 42 / 100;
    Ellipse(hdc, cx - rad, cy - rad, cx + rad, cy + rad);
    SelectObject(hdc, old_b);
    SelectObject(hdc, old);
    // ручка лупы
    let hx = cx + (rad as f32 * 0.7) as i32;
    let hy = cy + (rad as f32 * 0.7) as i32;
    line(hdc, pen, hx, hy, r.left + w * 82 / 100, r.top + h * 82 / 100);
    DeleteObject(pen as HGDIOBJ);
}

unsafe fn icon_refresh(hdc: HDC, r: &RECT) {
    let w = r.right - r.left;
    let cx = (r.left + r.right) as f32 / 2.0;
    let cy = (r.top + r.bottom) as f32 / 2.0;
    let rad = w as f32 * 0.30;
    let pen = CreatePen(PS_SOLID, stroke(w), TEXT_SOFT);
    let old = SelectObject(hdc, pen as HGDIOBJ);
    // Дуга ~300°, разрыв справа-вверху под стрелку.
    let a0 = 300.0f32;
    let a1 = 20.0f32;
    let n = 26;
    for i in 0..=n {
        let deg = a0 + (a1 - a0) * (i as f32 / n as f32);
        let a = deg.to_radians();
        let x = (cx + rad * a.cos()) as i32;
        let y = (cy + rad * a.sin()) as i32;
        if i == 0 {
            MoveToEx(hdc, x, y, std::ptr::null_mut());
        } else {
            LineTo(hdc, x, y);
        }
    }
    // Стрелка на конце дуги.
    let ae = a1.to_radians();
    let ex = cx + rad * ae.cos();
    let ey = cy + rad * ae.sin();
    let s = w as f32 * 0.20;
    LineTo(hdc, (ex - s) as i32, (ey - s * 0.2) as i32);
    MoveToEx(hdc, ex as i32, ey as i32, std::ptr::null_mut());
    LineTo(hdc, (ex + s * 0.2) as i32, (ey - s) as i32);
    SelectObject(hdc, old);
    DeleteObject(pen as HGDIOBJ);
}

// ---- Компоновка ---------------------------------------------------------

struct Layout {
    search: RECT,
    list: RECT,
    gear: RECT,
    refresh: RECT,
    back: RECT,
    autostart_card: RECT,
    autostart_toggle: RECT,
}

fn layout(app: &App, client: &RECT, page: Page) -> Layout {
    let pad = app.s(24);
    let w = client.right;
    let header_top = pad;
    let btn = app.s(36);

    let gear = rect(w - pad - btn, header_top, w - pad, header_top + btn);
    let refresh = rect(
        gear.left - app.s(10) - btn,
        header_top,
        gear.left - app.s(10),
        header_top + btn,
    );
    let back = rect(pad, header_top, pad + btn, header_top + btn);

    let (search_top, autostart_card, autostart_toggle) = match page {
        Page::Dashboard => {
            let header_bottom = header_top + app.s(48);
            (header_bottom + app.s(16), rect(0, 0, 0, 0), rect(0, 0, 0, 0))
        }
        Page::Settings => {
            let card_top = header_top + btn + app.s(16);
            let card = rect(pad, card_top, w - pad, card_top + app.s(64));
            let tw = app.s(48);
            let th = app.s(28);
            let tog = rect(
                card.right - app.s(16) - tw,
                card.top + (card.bottom - card.top - th) / 2,
                card.right - app.s(16),
                card.top + (card.bottom - card.top - th) / 2 + th,
            );
            (card.bottom + app.s(16), card, tog)
        }
    };

    let search = rect(pad, search_top, w - pad, search_top + app.s(42));
    let list = rect(pad, search.bottom + app.s(14), w - pad, client.bottom - pad);

    Layout {
        search,
        list,
        gear,
        refresh,
        back,
        autostart_card,
        autostart_toggle,
    }
}

fn row_metrics(app: &App) -> (i32, i32) {
    (app.s(66), app.s(10)) // (высота строки, отступ снизу)
}

// ---- Данные -------------------------------------------------------------

fn refresh_windows(app: &mut App) {
    app.windows = winapi::enumerate_windows();
    app.scroll = 0;
}

fn refresh_config(app: &mut App) {
    let targets = config::load_targets();
    let mut running: HashMap<String, String> = HashMap::new();
    for w in winapi::enumerate_windows() {
        running.entry(w.process.clone()).or_insert(w.title);
    }
    let mut rows: Vec<ConfigRow> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for t in &targets {
        let subtitle = running
            .get(t)
            .cloned()
            .unwrap_or_else(|| "не запущено".to_string());
        rows.push(ConfigRow {
            process: t.clone(),
            subtitle,
            in_config: true,
        });
        seen.insert(t.clone());
    }
    for (proc, title) in &running {
        if !seen.contains(proc) {
            rows.push(ConfigRow {
                process: proc.clone(),
                subtitle: title.clone(),
                in_config: false,
            });
        }
    }
    rows.sort_by(|a, b| a.process.cmp(&b.process));
    app.config_rows = rows;
    app.scroll = 0;
}

fn matches(search: &str, a: &str, b: &str) -> bool {
    if search.is_empty() {
        return true;
    }
    let s = search.to_lowercase();
    a.to_lowercase().contains(&s) || b.to_lowercase().contains(&s)
}

fn visible_count(app: &App) -> usize {
    match app.page {
        Page::Dashboard => app
            .windows
            .iter()
            .filter(|w| matches(&app.search, &w.title, &w.process))
            .count(),
        Page::Settings => app
            .config_rows
            .iter()
            .filter(|r| matches(&app.search, &r.process, &r.subtitle))
            .count(),
    }
}

// ---- Действия -----------------------------------------------------------

unsafe fn toggle_window(app: &mut App, index: usize) {
    let (pid, hwnd, hidden, process) = {
        let w = &app.windows[index];
        (w.pid, w.hwnd, w.hidden, w.process.clone())
    };

    if !hidden {
        match inject::set_affinity(pid, hwnd, WDA_EXCLUDEFROMCAPTURE) {
            Ok(()) => {
                let original = winapi::read_window_title(hwnd);
                let neutral = winapi::make_neutral_title(&process);
                winapi::set_window_title(hwnd, &neutral);
                app.masked.insert(hwnd, original);
                app.windows[index].hidden = true;
            }
            Err(msg) => {
                let full =
                    format!("{msg}\n\nВозможно, утилиту заблокировал защитник Windows.");
                message_box(app.hwnd, &full, "Ошибка доступа");
            }
        }
    } else {
        let _ = inject::set_affinity(pid, hwnd, WDA_NONE);
        if let Some(original) = app.masked.remove(&hwnd) {
            winapi::set_window_title(hwnd, &original);
        }
        app.windows[index].hidden = false;
    }
    // Гарантируем наличие анимируемого прогресса для этой пилюли.
    let hw = app.windows[index].hwnd;
    app.pill_win.entry(hw).or_insert(0.0);
}

fn toggle_config(app: &mut App, index: usize) {
    let row = &mut app.config_rows[index];
    row.in_config = !row.in_config;
    let proc = row.process.clone();
    if app.config_rows[index].in_config {
        config::add_target(&proc);
    } else {
        config::remove_target(&proc);
    }
    app.pill_cfg.entry(proc).or_insert(0.0);
}

unsafe fn message_box(parent: HWND, body: &str, caption: &str) {
    let b = wide(body);
    let c = wide(caption);
    MessageBoxW(parent, b.as_ptr(), c.as_ptr(), MB_OK | MB_ICONWARNING);
}

/// Возвращает оригинальные заголовки всем ещё живым замаскированным окнам.
unsafe fn restore_all_titles(app: &App) {
    for (hwnd, original) in &app.masked {
        if winapi::is_window(*hwnd) {
            winapi::set_window_title(*hwnd, original);
        }
    }
}

// ---- Отрисовка ----------------------------------------------------------

unsafe fn paint(app: &mut App, hdc: HDC, client: &RECT) {
    let w = client.right;
    let h = client.bottom;

    // Двойная буферизация.
    let mem = CreateCompatibleDC(hdc);
    let bmp = CreateCompatibleBitmap(hdc, w, h);
    let old_bmp = SelectObject(mem, bmp as HGDIOBJ);

    let bg = CreateSolidBrush(BG);
    let full = rect(0, 0, w, h);
    FillRect(mem, &full, bg);
    DeleteObject(bg as HGDIOBJ);

    app.hitboxes.clear();

    if let Some(tr) = app.transition.as_ref() {
        // Переход: рисуем обе страницы со смещением. Клики отключены.
        let push = tr.push;
        let raw = (tr.start.elapsed().as_secs_f32() / TRANSITION_DUR).clamp(0.0, 1.0);
        let t = ease_in_out(raw);
        let wf = w as f32;
        let third = wf / 3.0;
        // Dashboard всегда сзади, Settings всегда спереди («поверх»).
        let (front_off, back_off, back_dim) = if push {
            ((wf * (1.0 - t)) as i32, (-third * t) as i32, 0.4 * t)
        } else {
            ((wf * t) as i32, (-third * (1.0 - t)) as i32, 0.4 * (1.0 - t))
        };
        let dash_scroll = if app.page == Page::Dashboard {
            app.scroll
        } else {
            app.saved_scroll[0]
        };
        let set_scroll = if app.page == Page::Settings {
            app.scroll
        } else {
            app.saved_scroll[1]
        };

        paint_page(app, mem, Page::Dashboard, back_off, dash_scroll, false, false, client);
        dim_rect(mem, &full, (back_dim * 255.0) as u8);
        paint_page(app, mem, Page::Settings, front_off, set_scroll, false, false, client);
    } else {
        paint_page(app, mem, app.page, 0, app.scroll, true, true, client);
    }

    // На экран.
    BitBlt(hdc, 0, 0, w, h, mem, 0, 0, SRCCOPY);
    SelectObject(mem, old_bmp);
    DeleteObject(bmp as HGDIOBJ);
    DeleteDC(mem);
}

#[allow(clippy::too_many_arguments)]
unsafe fn paint_page(
    app: &mut App,
    hdc: HDC,
    page: Page,
    dx: i32,
    scroll: i32,
    interactive: bool,
    apply_appear: bool,
    client: &RECT,
) {
    let w = client.right;
    let pad = app.s(24);
    let lay = layout(app, client, page);

    // ---- Шапка ----
    match page {
        Page::Dashboard => {
            let tr = off(&rect(pad, lay.gear.top, w / 2, lay.gear.top + app.s(28)), dx);
            text(
                hdc,
                "BePrivate",
                &tr,
                TEXT,
                app.fonts.title,
                DT_LEFT | DT_TOP | DT_SINGLELINE,
            );
            let hidden = app.windows.iter().filter(|w| w.hidden).count();
            let sub = format!("{hidden} окон скрыто");
            let sr = off(
                &rect(pad, tr.bottom + app.s(2), w / 2 + app.s(60), tr.bottom + app.s(20)),
                dx,
            );
            text(
                hdc,
                &sub,
                &sr,
                if hidden > 0 { EMERALD } else { TEXT_DIM },
                app.fonts.subtitle,
                DT_LEFT | DT_TOP | DT_SINGLELINE,
            );
            // Кнопка «Обновить» (иконка).
            paint_icon_button(app, hdc, &lay.refresh, dx, HZ_REFRESH, interactive);
            let ri = shrink(&off(&lay.refresh, dx), app.s(8));
            icon_refresh(hdc, &ri);
            if interactive {
                app.hitboxes.push((off(&lay.refresh, dx), Action::Refresh, HZ_REFRESH));
            }
            // Кнопка «Настройки» (иконка ползунков).
            paint_icon_button(app, hdc, &lay.gear, dx, HZ_GEAR, interactive);
            let gi = shrink(&off(&lay.gear, dx), app.s(8));
            icon_sliders(hdc, &gi);
            if interactive {
                app.hitboxes.push((off(&lay.gear, dx), Action::GotoSettings, HZ_GEAR));
            }
        }
        Page::Settings => {
            paint_icon_button(app, hdc, &lay.back, dx, HZ_BACK, interactive);
            let bi = shrink(&off(&lay.back, dx), app.s(8));
            icon_back(hdc, &bi);
            if interactive {
                app.hitboxes.push((off(&lay.back, dx), Action::GotoDashboard, HZ_BACK));
            }
            let tr = off(
                &rect(lay.back.right + app.s(12), lay.back.top, w - pad, lay.back.bottom),
                dx,
            );
            text(
                hdc,
                "Автоприменение",
                &tr,
                TEXT,
                app.fonts.title,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );

            // Карточка автозапуска.
            let card = off(&lay.autostart_card, dx);
            let hov = *app.hover.get(&HZ_AUTOSTART).unwrap_or(&0.0);
            let fill = lerp_color(CARD, RAISED, hov);
            rounded(hdc, &card, app.s(12), Some(fill), Some((CARD_BORDER, app.s(1).max(1))));
            let tog = off(&lay.autostart_toggle, dx);
            let ctr = rect(
                card.left + app.s(16),
                card.top + app.s(13),
                tog.left - app.s(12),
                card.top + app.s(13) + app.s(18),
            );
            text(
                hdc,
                "Запускать мониторинг при старте Windows",
                &ctr,
                TEXT,
                app.fonts.row_title,
                DT_LEFT | DT_TOP | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
            let csr = rect(ctr.left, ctr.bottom + app.s(3), ctr.right, ctr.bottom + app.s(3) + app.s(16));
            text(
                hdc,
                "Фоновый агент прячет процессы из списка автоматически",
                &csr,
                TEXT_DIM,
                app.fonts.row_sub,
                DT_LEFT | DT_TOP | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
            draw_toggle(app, hdc, &tog, app.autostart_pos);
            if interactive {
                app.hitboxes.push((card, Action::ToggleAutostart, HZ_AUTOSTART));
            }
        }
    }

    // ---- Поле поиска (карточка + иконка) ----
    let search = off(&lay.search, dx);
    rounded(hdc, &search, app.s(12), Some(CARD), Some((CARD_BORDER, app.s(1).max(1))));
    let cy = (search.top + search.bottom) / 2;
    let ic = rect(search.left + app.s(14), cy - app.s(9), search.left + app.s(32), cy + app.s(9));
    icon_search(hdc, &ic);
    if !interactive {
        // Во время анимации реальный EDIT спрятан — рисуем плейсхолдер/текст.
        let tr = rect(search.left + app.s(40), search.top, search.right - app.s(12), search.bottom);
        let (label, color) = if app.search.is_empty() {
            ("Поиск процесса или заголовка окна...", TEXT_DIM)
        } else {
            (app.search.as_str(), TEXT_SOFT)
        };
        text(hdc, label, &tr, color, app.fonts.button, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
    }

    // ---- Список (с клиппингом) ----
    let list = off(&lay.list, dx);
    let clip = CreateRectRgn(list.left, list.top, list.right, list.bottom);
    SelectClipRgn(hdc, clip);
    match page {
        Page::Dashboard => paint_window_rows(app, hdc, &list, scroll, interactive, apply_appear),
        Page::Settings => paint_config_rows(app, hdc, &list, scroll, interactive, apply_appear),
    }
    SelectClipRgn(hdc, std::ptr::null_mut());
    DeleteObject(clip as HGDIOBJ);
}

fn shrink(r: &RECT, by: i32) -> RECT {
    rect(r.left + by, r.top + by, r.right - by, r.bottom - by)
}

unsafe fn paint_icon_button(
    app: &mut App,
    hdc: HDC,
    base: &RECT,
    dx: i32,
    zone: u64,
    interactive: bool,
) {
    let r = off(base, dx);
    let hov = if interactive {
        *app.hover.entry(zone).or_insert(0.0)
    } else {
        0.0
    };
    let fill = lerp_color(CARD, RAISED, hov);
    rounded(hdc, &r, app.s(8), Some(fill), Some((CARD_BORDER, app.s(1).max(1))));
}

unsafe fn draw_toggle(app: &App, hdc: HDC, r: &RECT, pos: f32) {
    let h = r.bottom - r.top;
    let track = lerp_color(TRACK_OFF, ACCENT, pos);
    rounded(hdc, r, h / 2, Some(track), None);
    let d = h - app.s(6);
    let x0 = (r.left + app.s(3)) as f32;
    let x1 = (r.right - d - app.s(3)) as f32;
    let x = (x0 + (x1 - x0) * pos.clamp(0.0, 1.0)) as i32;
    let knob = CreateSolidBrush(TEXT);
    let old = SelectObject(hdc, knob as HGDIOBJ);
    let oldp = SelectObject(hdc, GetStockObject(NULL_PEN));
    Ellipse(hdc, x, r.top + app.s(3), x + d, r.top + app.s(3) + d);
    SelectObject(hdc, old);
    SelectObject(hdc, oldp);
    DeleteObject(knob as HGDIOBJ);
}

unsafe fn paint_avatar(app: &App, hdc: HDC, r: &RECT, letter: char, accent: COLORREF) {
    rounded(hdc, r, app.s(10), Some(BG), Some((CARD_BORDER, app.s(1).max(1))));
    let mut s = String::new();
    s.push(letter.to_ascii_uppercase());
    text(
        hdc,
        &s,
        r,
        accent,
        app.fonts.row_title,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
    );
}

/// Пилюля статуса с кроссфейдом. `prog` 0..1 (1 = активное состояние).
unsafe fn paint_pill(
    app: &App,
    hdc: HDC,
    r: &RECT,
    prog: f32,
    active_color: COLORREF,
    label_on: &str,
    label_off: &str,
) {
    let h = r.bottom - r.top;
    let fill = lerp_color(CARD, active_color, prog);
    let border = lerp_color(CARD_BORDER, active_color, prog);
    rounded(hdc, r, h / 2, Some(fill), Some((border, app.s(1).max(1))));
    let label = if prog >= 0.5 { label_on } else { label_off };
    let tc = lerp_color(TEXT_DIM, TEXT, prog);
    text(hdc, label, r, tc, app.fonts.button, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
}

/// Коэффициент появления k-й видимой строки (0 скрыта .. 1 на месте).
fn appear_factor(app: &App, k: usize, apply: bool) -> f32 {
    if !apply {
        return 1.0;
    }
    match app.appear_start {
        Some(s) => {
            let e = s.elapsed().as_secs_f32();
            let local = (e - k as f32 * APPEAR_STAGGER) / APPEAR_DUR;
            ease_out(local.clamp(0.0, 1.0))
        }
        None => 1.0,
    }
}

unsafe fn paint_window_rows(
    app: &mut App,
    hdc: HDC,
    list: &RECT,
    scroll: i32,
    interactive: bool,
    apply_appear: bool,
) {
    let (rh, gap) = row_metrics(app);
    let mut y = list.top - scroll;
    let indices: Vec<usize> = (0..app.windows.len())
        .filter(|&i| {
            let w = &app.windows[i];
            matches(&app.search, &w.title, &w.process)
        })
        .collect();

    for (order, &i) in indices.iter().enumerate() {
        let p = appear_factor(app, order, apply_appear);
        let rise = ((1.0 - p) * app.s(APPEAR_RISE) as f32) as i32;
        let row = rect(list.left, y + rise, list.right, y + rise + rh);
        if p > 0.02 && row.bottom >= list.top && row.top <= list.bottom {
            let (title, process, hidden, letter, hwnd) = {
                let w = &app.windows[i];
                let letter = w
                    .process
                    .chars()
                    .next()
                    .or_else(|| w.title.chars().next())
                    .unwrap_or('P');
                (w.title.clone(), w.process.clone(), w.hidden, letter, w.hwnd)
            };
            let prog = *app.pill_win.entry(hwnd).or_insert(if hidden { 1.0 } else { 0.0 });
            let zone = HZ_ROW_DASH + i as u64;
            let hov = if interactive {
                *app.hover.entry(zone).or_insert(0.0)
            } else {
                0.0
            };
            let fill = lerp_color(CARD, RAISED, hov);
            rounded(hdc, &row, app.s(12), Some(fill), Some((CARD_BORDER, app.s(1).max(1))));

            // Акцентная изумрудная полоска слева при активном скрытии.
            if prog > 0.02 {
                let bar = rect(row.left, row.top + app.s(14), row.left + app.s(3), row.bottom - app.s(14));
                rounded(hdc, &bar, app.s(2), Some(lerp_color(CARD, EMERALD, prog)), None);
            }

            let av = rect(
                row.left + app.s(16),
                row.top + (rh - app.s(38)) / 2,
                row.left + app.s(16) + app.s(38),
                row.top + (rh - app.s(38)) / 2 + app.s(38),
            );
            paint_avatar(app, hdc, &av, letter, ACCENT);

            let pill_w = app.s(112);
            let pill_h = app.s(30);
            let pill = rect(
                row.right - app.s(16) - pill_w,
                row.top + (rh - pill_h) / 2,
                row.right - app.s(16),
                row.top + (rh - pill_h) / 2 + pill_h,
            );

            let tr = rect(av.right + app.s(14), row.top + app.s(13), pill.left - app.s(10), row.top + app.s(13) + app.s(18));
            text(hdc, &title, &tr, TEXT, app.fonts.row_title, DT_LEFT | DT_TOP | DT_SINGLELINE | DT_END_ELLIPSIS);
            let sr = rect(tr.left, tr.bottom + app.s(2), tr.right, tr.bottom + app.s(2) + app.s(16));
            text(hdc, &process, &sr, TEXT_DIM, app.fonts.row_sub, DT_LEFT | DT_TOP | DT_SINGLELINE | DT_END_ELLIPSIS);

            paint_pill(app, hdc, &pill, prog, EMERALD, "Скрыто", "Показывать");

            // Плавное проявление строки.
            if p < 1.0 {
                dim_rect(hdc, &row, ((1.0 - p) * 255.0) as u8);
            }
            if interactive {
                app.hitboxes.push((row, Action::ToggleWindow(i), zone));
            }
        }
        y += rh + gap;
    }

    if indices.is_empty() {
        let msg = rect(list.left, list.top + app.s(40), list.right, list.top + app.s(80));
        text(hdc, "Нет активных окон", &msg, TEXT_DIM, app.fonts.row_sub, DT_CENTER | DT_TOP | DT_SINGLELINE);
    }
}

unsafe fn paint_config_rows(
    app: &mut App,
    hdc: HDC,
    list: &RECT,
    scroll: i32,
    interactive: bool,
    apply_appear: bool,
) {
    let (rh, gap) = row_metrics(app);
    let mut y = list.top - scroll;
    let indices: Vec<usize> = (0..app.config_rows.len())
        .filter(|&i| {
            let r = &app.config_rows[i];
            matches(&app.search, &r.process, &r.subtitle)
        })
        .collect();

    for (order, &i) in indices.iter().enumerate() {
        let p = appear_factor(app, order, apply_appear);
        let rise = ((1.0 - p) * app.s(APPEAR_RISE) as f32) as i32;
        let row = rect(list.left, y + rise, list.right, y + rise + rh);
        if p > 0.02 && row.bottom >= list.top && row.top <= list.bottom {
            let (process, subtitle, in_config, letter) = {
                let r = &app.config_rows[i];
                let letter = r.process.chars().next().unwrap_or('P');
                (r.process.clone(), r.subtitle.clone(), r.in_config, letter)
            };
            let prog = *app
                .pill_cfg
                .entry(process.clone())
                .or_insert(if in_config { 1.0 } else { 0.0 });
            let zone = HZ_ROW_CFG + i as u64;
            let hov = if interactive {
                *app.hover.entry(zone).or_insert(0.0)
            } else {
                0.0
            };
            let fill = lerp_color(CARD, RAISED, hov);
            rounded(hdc, &row, app.s(12), Some(fill), Some((CARD_BORDER, app.s(1).max(1))));

            let av = rect(
                row.left + app.s(16),
                row.top + (rh - app.s(38)) / 2,
                row.left + app.s(16) + app.s(38),
                row.top + (rh - app.s(38)) / 2 + app.s(38),
            );
            paint_avatar(app, hdc, &av, letter, ACCENT);

            let pill_w = app.s(112);
            let pill_h = app.s(30);
            let pill = rect(
                row.right - app.s(16) - pill_w,
                row.top + (rh - pill_h) / 2,
                row.right - app.s(16),
                row.top + (rh - pill_h) / 2 + pill_h,
            );

            let tr = rect(av.right + app.s(14), row.top + app.s(13), pill.left - app.s(10), row.top + app.s(13) + app.s(18));
            text(hdc, &process, &tr, TEXT, app.fonts.row_title, DT_LEFT | DT_TOP | DT_SINGLELINE | DT_END_ELLIPSIS);
            let sr = rect(tr.left, tr.bottom + app.s(2), tr.right, tr.bottom + app.s(2) + app.s(16));
            text(hdc, &subtitle, &sr, TEXT_DIM, app.fonts.row_sub, DT_LEFT | DT_TOP | DT_SINGLELINE | DT_END_ELLIPSIS);

            paint_pill(app, hdc, &pill, prog, ACCENT, "В списке", "Добавить");

            if p < 1.0 {
                dim_rect(hdc, &row, ((1.0 - p) * 255.0) as u8);
            }
            if interactive {
                app.hitboxes.push((row, Action::ToggleConfig(i), zone));
            }
        }
        y += rh + gap;
    }
}

// ---- Прокрутка ----------------------------------------------------------

fn content_height(app: &App) -> i32 {
    let (rh, gap) = row_metrics(app);
    let count = visible_count(app) as i32;
    if count == 0 {
        0
    } else {
        count * (rh + gap) - gap
    }
}

fn clamp_scroll(app: &mut App, client: &RECT) {
    let lay = layout(app, client, app.page);
    let view = lay.list.bottom - lay.list.top;
    let max = (content_height(app) - view).max(0);
    if app.scroll < 0 {
        app.scroll = 0;
    }
    if app.scroll > max {
        app.scroll = max;
    }
}

// ---- Движок анимаций ----------------------------------------------------

unsafe fn ensure_timer(app: &mut App) {
    if !app.anim_active {
        app.last_frame = Instant::now();
        SetTimer(app.hwnd, TIMER_ANIM, ANIM_INTERVAL_MS, None);
        app.anim_active = true;
    }
}

/// Кадронезависимый коэффициент сглаживания для постоянной времени `tau`.
fn smooth_factor(dt: f32, tau: f32) -> f32 {
    if tau <= 0.0 {
        1.0
    } else {
        1.0 - (-dt / tau).exp()
    }
}

/// Один кадр: шаг всех активных анимаций. Возвращает true, если есть незавершённые.
unsafe fn step(app: &mut App, dt: f32) -> bool {
    let mut active = false;
    let f_hover = smooth_factor(dt, TAU_HOVER);
    let f_toggle = smooth_factor(dt, TAU_TOGGLE);

    // Переход страниц.
    if let Some(tr) = app.transition.as_ref() {
        if tr.start.elapsed().as_secs_f32() >= TRANSITION_DUR {
            app.transition = None;
            ShowWindow(app.edit, SW_SHOW);
            let c = client_rect(app.hwnd);
            position_edit(app, &c);
            if app.appear_pending {
                app.appear_start = Some(Instant::now());
                app.appear_pending = false;
            }
        } else {
            active = true;
        }
    }

    // Hover-подсветка.
    let hot = app.hover_hot;
    let keys: Vec<u64> = app.hover.keys().copied().collect();
    for k in keys {
        let tgt = if Some(k) == hot { 1.0 } else { 0.0 };
        let v = app.hover.get_mut(&k).unwrap();
        let d = tgt - *v;
        if d.abs() < SNAP {
            *v = tgt;
            if tgt == 0.0 {
                app.hover.remove(&k);
            }
        } else {
            *v += d * f_hover;
            active = true;
        }
    }

    // Тумблер автозапуска.
    {
        let tgt = if app.autostart { 1.0 } else { 0.0 };
        let d = tgt - app.autostart_pos;
        if d.abs() < SNAP {
            app.autostart_pos = tgt;
        } else {
            app.autostart_pos += d * f_toggle;
            active = true;
        }
    }

    // Пилюли окон.
    let hidden: HashMap<isize, bool> = app.windows.iter().map(|w| (w.hwnd, w.hidden)).collect();
    let keys: Vec<isize> = app.pill_win.keys().copied().collect();
    for k in keys {
        let present = hidden.contains_key(&k);
        let tgt = if *hidden.get(&k).unwrap_or(&false) { 1.0 } else { 0.0 };
        let v = app.pill_win.get_mut(&k).unwrap();
        let d = tgt - *v;
        if d.abs() < SNAP {
            *v = tgt;
            if !present || tgt == 0.0 {
                app.pill_win.remove(&k);
            }
        } else {
            *v += d * f_toggle;
            active = true;
        }
    }

    // Пилюли конфига.
    let inc: HashMap<String, bool> = app
        .config_rows
        .iter()
        .map(|r| (r.process.clone(), r.in_config))
        .collect();
    let keys: Vec<String> = app.pill_cfg.keys().cloned().collect();
    for k in keys {
        let present = inc.contains_key(&k);
        let tgt = if *inc.get(&k).unwrap_or(&false) { 1.0 } else { 0.0 };
        let v = app.pill_cfg.get_mut(&k).unwrap();
        let d = tgt - *v;
        if d.abs() < SNAP {
            *v = tgt;
            if !present || tgt == 0.0 {
                app.pill_cfg.remove(&k);
            }
        } else {
            *v += d * f_toggle;
            active = true;
        }
    }

    // Появление строк.
    if let Some(s) = app.appear_start {
        let n = visible_count(app) as f32;
        let total = APPEAR_DUR + (n - 1.0).max(0.0) * APPEAR_STAGGER;
        if s.elapsed().as_secs_f32() > total {
            app.appear_start = None;
        } else {
            active = true;
        }
    }

    active
}

unsafe fn tick(app: &mut App) {
    let now = Instant::now();
    let dt = (now - app.last_frame).as_secs_f32().clamp(0.0, 0.1);
    app.last_frame = now;
    let active = step(app, dt);
    InvalidateRect(app.hwnd, std::ptr::null(), 0);
    if !active {
        KillTimer(app.hwnd, TIMER_ANIM);
        app.anim_active = false;
    }
}

// ---- Позиционирование поля поиска ---------------------------------------

unsafe fn position_edit(app: &App, client: &RECT) {
    let lay = layout(app, client, app.page);
    let r = lay.search;
    let left = r.left + app.s(40);
    // Однострочный EDIT центрирует текст вертикально, только если его высота
    // близка к высоте строки. Иначе текст/подсказка липнут к верху карточки.
    // Поэтому меряем высоту шрифта и делаем поле высотой в одну строку,
    // центрируя его в карточке поиска.
    let dc = GetDC(app.edit);
    let old = SelectObject(dc, app.fonts.button as HGDIOBJ);
    let mut tm: TEXTMETRICW = std::mem::zeroed();
    GetTextMetricsW(dc, &mut tm);
    SelectObject(dc, old);
    ReleaseDC(app.edit, dc);
    let line_h = tm.tmHeight + app.s(4);
    let card_h = r.bottom - r.top;
    let edit_h = line_h.min(card_h);
    let top = r.top + (card_h - edit_h) / 2;
    MoveWindow(
        app.edit,
        left,
        top,
        (r.right - app.s(12)) - left,
        edit_h,
        1,
    );
}

// ---- Оконная процедура --------------------------------------------------

unsafe fn client_rect(hwnd: HWND) -> RECT {
    let mut r = rect(0, 0, 0, 0);
    GetClientRect(hwnd, &mut r);
    r
}

unsafe extern "system" fn wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CREATE => {
            let cs = lparam as *const CREATESTRUCTW;
            let app_ptr = (*cs).lpCreateParams as *mut App;
            (*app_ptr).hwnd = hwnd;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, app_ptr as isize);

            // Тёмная рамка/заголовок окна (иначе неклиентская область белая).
            let dark: i32 = 1;
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
                &dark as *const i32 as *const c_void,
                std::mem::size_of::<i32>() as u32,
            );

            // Иконка окна (заголовок + Alt-Tab) — ресурс ID 2.
            let hinst = GetModuleHandleW(std::ptr::null());
            let icon = LoadIconW(hinst, 2 as PCWSTR);
            if !icon.is_null() {
                SendMessageW(hwnd, WM_SETICON, ICON_SMALL as WPARAM, icon as LPARAM);
                SendMessageW(hwnd, WM_SETICON, ICON_BIG as WPARAM, icon as LPARAM);
            }

            let dpi = GetDpiForWindow(hwnd).max(96) as i32;
            (*app_ptr).dpi = dpi;
            (*app_ptr).fonts = make_fonts(dpi);
            (*app_ptr).autostart_pos = if (*app_ptr).autostart { 1.0 } else { 0.0 };

            // Поле поиска.
            let cls = wide("EDIT");
            let empty = wide("");
            let edit = CreateWindowExW(
                0,
                cls.as_ptr(),
                empty.as_ptr(),
                WS_CHILD | WS_VISIBLE | ES_AUTOHSCROLL as u32,
                0,
                0,
                10,
                10,
                hwnd,
                std::ptr::null_mut(),
                GetModuleHandleW(std::ptr::null()),
                std::ptr::null(),
            );
            (*app_ptr).edit = edit;
            SendMessageW(edit, WM_SETFONT, (*app_ptr).fonts.button as WPARAM, 1);
            let cue = wide("Поиск процесса или заголовка окна...");
            SendMessageW(edit, EM_SETCUEBANNER, 1, cue.as_ptr() as LPARAM);

            SetTimer(hwnd, TIMER_TITLE, 400, None);
            let client = client_rect(hwnd);
            position_edit(&*app_ptr, &client);
            // Появление стартового списка.
            (*app_ptr).appear_start = Some(Instant::now());
            ensure_timer(&mut *app_ptr);
            0
        }
        WM_COMMAND => {
            let app = app_from(hwnd);
            if app.is_null() {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            let code = (wparam >> 16) as u32;
            if code == EN_CHANGE {
                let mut buf = [0u16; 256];
                let n = GetWindowTextW((*app).edit, buf.as_mut_ptr(), 256);
                (*app).search = String::from_utf16_lossy(&buf[..n as usize]);
                (*app).scroll = 0;
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            0
        }
        WM_CTLCOLOREDIT => {
            let app = app_from(hwnd);
            if !app.is_null() {
                let hdc = wparam as HDC;
                SetBkColor(hdc, CARD);
                SetTextColor(hdc, TEXT_SOFT);
                return (*app).edit_bg as LRESULT;
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_PAINT => {
            let app = app_from(hwnd);
            if app.is_null() {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            let client = client_rect(hwnd);
            paint(&mut *app, hdc, &client);
            EndPaint(hwnd, &ps);
            0
        }
        WM_ERASEBKGND => 1,
        WM_SIZE => {
            let app = app_from(hwnd);
            if !app.is_null() {
                let client = client_rect(hwnd);
                if (*app).transition.is_none() {
                    position_edit(&*app, &client);
                }
                clamp_scroll(&mut *app, &client);
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            0
        }
        WM_MOUSEWHEEL => {
            let app = app_from(hwnd);
            if !app.is_null() {
                let delta = ((wparam >> 16) & 0xFFFF) as i16 as i32;
                let (rh, gap) = row_metrics(&*app);
                (*app).scroll -= delta / 120 * (rh + gap);
                let client = client_rect(hwnd);
                clamp_scroll(&mut *app, &client);
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            0
        }
        WM_MOUSEMOVE => {
            let app = app_from(hwnd);
            if !app.is_null() {
                let x = lo(lparam);
                let y = hi(lparam);
                let hot = (*app)
                    .hitboxes
                    .iter()
                    .find(|(r, _, _)| pt_in(r, x, y))
                    .map(|(_, _, id)| *id);
                if hot != (*app).hover_hot {
                    (*app).hover_hot = hot;
                    if let Some(id) = hot {
                        (*app).hover.entry(id).or_insert(0.0);
                    }
                    ensure_timer(&mut *app);
                }
                if !(*app).mouse_tracking {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    TrackMouseEvent(&mut tme);
                    (*app).mouse_tracking = true;
                }
            }
            0
        }
        WM_MOUSELEAVE => {
            let app = app_from(hwnd);
            if !app.is_null() {
                (*app).mouse_tracking = false;
                if (*app).hover_hot.is_some() {
                    (*app).hover_hot = None;
                    ensure_timer(&mut *app);
                }
            }
            0
        }
        WM_LBUTTONDOWN => {
            let app = app_from(hwnd);
            if !app.is_null() && (*app).transition.is_none() {
                let x = lo(lparam);
                let y = hi(lparam);
                let action = (*app)
                    .hitboxes
                    .iter()
                    .find(|(r, _, _)| pt_in(r, x, y))
                    .map(|(_, a, _)| *a);
                if let Some(a) = action {
                    handle_action(&mut *app, a);
                }
            }
            0
        }
        WM_SETCURSOR => {
            let app = app_from(hwnd);
            if !app.is_null() && (lparam as u32 & 0xFFFF) == HTCLIENT {
                let mut p = POINT { x: 0, y: 0 };
                GetCursorPos(&mut p);
                ScreenToClient(hwnd, &mut p);
                let over = (*app).hitboxes.iter().any(|(r, _, _)| pt_in(r, p.x, p.y));
                if over {
                    let cur = LoadCursorW(std::ptr::null_mut(), IDC_HAND);
                    SetCursor(cur);
                    return 1;
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_TIMER => {
            let app = app_from(hwnd);
            if app.is_null() {
                return 0;
            }
            if wparam == TIMER_ANIM {
                tick(&mut *app);
                return 0;
            }
            if wparam == TIMER_TITLE {
                // Удерживаем нейтральные заголовки поверх авто-обновлений приложений.
                let entries: Vec<isize> = (*app).masked.keys().copied().collect();
                for hwnd_t in entries {
                    if !winapi::is_window(hwnd_t) {
                        (*app).masked.remove(&hwnd_t);
                        continue;
                    }
                    if let Some(wi) = (*app).windows.iter().find(|w| w.hwnd == hwnd_t) {
                        let neutral = winapi::make_neutral_title(&wi.process);
                        if winapi::read_window_title(hwnd_t) != neutral {
                            winapi::set_window_title(hwnd_t, &neutral);
                        }
                    }
                }
            }
            0
        }
        WM_DPICHANGED => {
            let app = app_from(hwnd);
            if !app.is_null() {
                let dpi = (wparam & 0xFFFF) as i32;
                (*app).dpi = dpi.max(96);
                (*app).fonts.destroy();
                (*app).fonts = make_fonts((*app).dpi);
                SendMessageW((*app).edit, WM_SETFONT, (*app).fonts.button as WPARAM, 1);
                let prc = lparam as *const RECT;
                SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    (*prc).left,
                    (*prc).top,
                    (*prc).right - (*prc).left,
                    (*prc).bottom - (*prc).top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                let client = client_rect(hwnd);
                position_edit(&*app, &client);
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            0
        }
        WM_DESTROY => {
            let app = app_from(hwnd);
            if !app.is_null() {
                KillTimer(hwnd, TIMER_TITLE);
                if (*app).anim_active {
                    KillTimer(hwnd, TIMER_ANIM);
                }
                // Восстанавливаем оригинальные заголовки всех замаскированных окон.
                restore_all_titles(&*app);
                (*app).fonts.destroy();
                DeleteObject((*app).edit_bg as HGDIOBJ);
                drop(Box::from_raw(app));
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            }
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn app_from(hwnd: HWND) -> *mut App {
    GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut App
}

unsafe fn start_transition(app: &mut App, push: bool) {
    app.transition = Some(Transition {
        push,
        start: Instant::now(),
    });
    app.appear_pending = true;
    // Прячем EDIT: его нельзя сместить в off-screen буфер.
    ShowWindow(app.edit, SW_HIDE);
    ensure_timer(app);
    InvalidateRect(app.hwnd, std::ptr::null(), 0);
}

unsafe fn handle_action(app: &mut App, action: Action) {
    match action {
        Action::GotoSettings => {
            if app.page == Page::Settings {
                return;
            }
            app.saved_scroll[Page::Dashboard.index()] = app.scroll;
            app.page = Page::Settings;
            app.search.clear();
            SetWindowTextW_edit(app);
            refresh_config(app);
            app.scroll = app.saved_scroll[Page::Settings.index()];
            let c = client_rect(app.hwnd);
            clamp_scroll(app, &c);
            start_transition(app, true);
        }
        Action::GotoDashboard => {
            if app.page == Page::Dashboard {
                return;
            }
            app.saved_scroll[Page::Settings.index()] = app.scroll;
            app.page = Page::Dashboard;
            app.search.clear();
            SetWindowTextW_edit(app);
            refresh_windows(app);
            app.scroll = app.saved_scroll[Page::Dashboard.index()];
            let c = client_rect(app.hwnd);
            clamp_scroll(app, &c);
            start_transition(app, false);
        }
        Action::Refresh => {
            refresh_windows(app);
            app.appear_start = Some(Instant::now());
            ensure_timer(app);
            InvalidateRect(app.hwnd, std::ptr::null(), 0);
        }
        Action::ToggleAutostart => {
            let res = if app.autostart {
                autostart::disable()
            } else {
                autostart::enable()
            };
            match res {
                Ok(()) => app.autostart = !app.autostart,
                Err(msg) => message_box(app.hwnd, &msg, "Ошибка автозапуска"),
            }
            ensure_timer(app);
            InvalidateRect(app.hwnd, std::ptr::null(), 0);
        }
        Action::ToggleWindow(i) => {
            toggle_window(app, i);
            ensure_timer(app);
            InvalidateRect(app.hwnd, std::ptr::null(), 0);
        }
        Action::ToggleConfig(i) => {
            toggle_config(app, i);
            ensure_timer(app);
            InvalidateRect(app.hwnd, std::ptr::null(), 0);
        }
    }
}

#[allow(non_snake_case)]
unsafe fn SetWindowTextW_edit(app: &App) {
    let empty = wide("");
    SetWindowTextW(app.edit, empty.as_ptr());
}

// ---- Точка входа GUI ----------------------------------------------------

pub fn run() {
    unsafe {
        let hinstance = GetModuleHandleW(std::ptr::null());
        let class_name = wide("BePrivateWindow");

        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            // Иконка приложения — ресурс ID 2 (ID 1 занят манифестом).
            hIcon: LoadIconW(hinstance, 2 as PCWSTR),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name.as_ptr(),
        };
        RegisterClassW(&wc);

        let mut app = Box::new(App {
            hwnd: std::ptr::null_mut(),
            edit: std::ptr::null_mut(),
            page: Page::Dashboard,
            dpi: 96,
            scroll: 0,
            saved_scroll: [0, 0],
            search: String::new(),
            windows: Vec::new(),
            config_rows: Vec::new(),
            masked: HashMap::new(),
            autostart: autostart::is_enabled(),
            hitboxes: Vec::new(),
            fonts: Fonts {
                title: std::ptr::null_mut(),
                subtitle: std::ptr::null_mut(),
                row_title: std::ptr::null_mut(),
                row_sub: std::ptr::null_mut(),
                button: std::ptr::null_mut(),
            },
            edit_bg: CreateSolidBrush(CARD),
            anim_active: false,
            last_frame: Instant::now(),
            transition: None,
            appear_start: None,
            appear_pending: false,
            autostart_pos: 0.0,
            hover: HashMap::new(),
            hover_hot: None,
            pill_win: HashMap::new(),
            pill_cfg: HashMap::new(),
            mouse_tracking: false,
        });
        // Стартовые данные до показа окна.
        app.windows = winapi::enumerate_windows();

        let title = wide("BePrivate");
        let app_ptr = Box::into_raw(app);
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            560,
            720,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinstance,
            app_ptr as *const c_void,
        );

        if hwnd.is_null() {
            drop(Box::from_raw(app_ptr));
            return;
        }

        ShowWindow(hwnd, SW_SHOW);
        UpdateWindow(hwnd);

        // Повышаем точность системного таймера до 1 мс, иначе SetTimer
        // квантуется до ~15.6 мс и анимации дёргаются.
        timeBeginPeriod(1);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        timeEndPeriod(1);
    }
}
