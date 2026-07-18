//! Тонкая безопасная обёртка над Win32 API для работы с окнами:
//! перечисление, чтение заголовков, статус захвата, имена процессов.

use std::cell::RefCell;
use std::collections::HashMap;

use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::{CloseHandle, FALSE, HWND, LPARAM, TRUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
    TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowDisplayAffinity, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, IsWindow, IsWindowVisible, SetWindowTextW,
};

/// Окно исключается из захвата экрана DWM (Windows 10 2004+).
pub const WDA_NONE: u32 = 0x0000_0000;
pub const WDA_EXCLUDEFROMCAPTURE: u32 = 0x0000_0011;

/// Информация об открытом окне верхнего уровня.
#[derive(Clone)]
pub struct WindowInfo {
    pub hwnd: isize,
    pub pid: u32,
    pub title: String,
    pub process: String,
    pub hidden: bool,
}

/// Читает заголовок окна напрямую из системы (актуальное значение).
pub fn read_window_title(hwnd: isize) -> String {
    unsafe {
        let hwnd = hwnd as HWND;
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (len + 1) as usize];
        let n = GetWindowTextW(hwnd, buf.as_mut_ptr(), len + 1);
        if n <= 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..n as usize])
    }
}

/// Устанавливает заголовок окна (для маскировки в Alt+Tab).
pub fn set_window_title(hwnd: isize, title: &str) -> bool {
    let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe { SetWindowTextW(hwnd as HWND, wide.as_ptr()) != FALSE }
}

/// Текущий статус защиты окна от захвата.
pub fn get_display_affinity(hwnd: isize) -> u32 {
    unsafe {
        let mut affinity: u32 = 0;
        if GetWindowDisplayAffinity(hwnd as HWND, &mut affinity) != FALSE {
            affinity
        } else {
            WDA_NONE
        }
    }
}

/// Проверка, что дескриптор всё ещё указывает на существующее окно.
pub fn is_window(hwnd: isize) -> bool {
    unsafe { IsWindow(hwnd as HWND) != FALSE }
}

/// PID процесса-владельца окна.
pub fn window_pid(hwnd: isize) -> u32 {
    unsafe {
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd as HWND, &mut pid);
        pid
    }
}

// Собираем результат перечисления в локальном для потока буфере,
// чтобы не тащить состояние через сырой указатель LPARAM.
thread_local! {
    static ENUM_BUFFER: RefCell<Vec<(isize, u32, String)>> = const { RefCell::new(Vec::new()) };
}

unsafe extern "system" fn enum_proc(hwnd: HWND, _: LPARAM) -> BOOL {
    if IsWindowVisible(hwnd) == FALSE {
        return TRUE;
    }
    let len = GetWindowTextLengthW(hwnd);
    if len <= 0 {
        return TRUE;
    }
    let mut buf = vec![0u16; (len + 1) as usize];
    let n = GetWindowTextW(hwnd, buf.as_mut_ptr(), len + 1);
    if n <= 0 {
        return TRUE;
    }
    let title = String::from_utf16_lossy(&buf[..n as usize]);
    if title.is_empty() || title == "Program Manager" || title == "BePrivate" {
        return TRUE;
    }
    let mut pid: u32 = 0;
    GetWindowThreadProcessId(hwnd, &mut pid);

    ENUM_BUFFER.with(|b| b.borrow_mut().push((hwnd as isize, pid, title)));
    TRUE
}

/// Перечисляет видимые окна верхнего уровня с заголовками.
pub fn enumerate_windows() -> Vec<WindowInfo> {
    ENUM_BUFFER.with(|b| b.borrow_mut().clear());
    unsafe {
        EnumWindows(Some(enum_proc), 0);
    }
    let raw = ENUM_BUFFER.with(|b| std::mem::take(&mut *b.borrow_mut()));

    // Единый снимок процессов: PID -> имя exe. Быстрее, чем открывать каждый процесс.
    let names = process_names();

    raw.into_iter()
        .map(|(hwnd, pid, title)| {
            let process = names
                .get(&pid)
                .cloned()
                .unwrap_or_else(|| "unknown.exe".to_string());
            let hidden = get_display_affinity(hwnd) == WDA_EXCLUDEFROMCAPTURE;
            WindowInfo {
                hwnd,
                pid,
                title,
                process,
                hidden,
            }
        })
        .collect()
}

/// Снимок всех процессов: PID -> имя исполняемого файла (нижний регистр).
pub fn process_names() -> HashMap<u32, String> {
    let mut map = HashMap::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap.is_null() || snap as isize == -1 {
            return map;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;

        if Process32FirstW(snap, &mut entry) != FALSE {
            loop {
                let name = wide_to_string(&entry.szExeFile);
                if !name.is_empty() {
                    map.insert(entry.th32ProcessID, name.to_lowercase());
                }
                if Process32NextW(snap, &mut entry) == FALSE {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    map
}

fn wide_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Нейтральный заголовок на основе имени процесса ("telegram.exe" -> "Telegram").
pub fn make_neutral_title(process: &str) -> String {
    if process.is_empty() || process == "unknown.exe" {
        return "Приложение".to_string();
    }
    let base = process.rsplit_once('.').map(|(b, _)| b).unwrap_or(process);
    if base.is_empty() {
        return "Приложение".to_string();
    }
    let mut chars = base.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => "Приложение".to_string(),
    }
}
