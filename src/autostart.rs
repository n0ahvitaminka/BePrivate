//! Автозапуск фонового агента через HKCU\...\Run.
//!
//! Записывает путь к текущему exe с аргументом --agent. Так как это единый
//! портативный exe, определять .py/.exe (как в Python-версии) не нужно.

use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_SZ,
};

const APP_NAME: &str = "BePrivate";
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Команда автозапуска: "путь\к\BePrivate.exe" --agent
fn autostart_command() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    Some(format!("\"{}\" --agent", exe.display()))
}

/// Прописан ли автозапуск.
pub fn is_enabled() -> bool {
    let key_path = wide(RUN_KEY);
    let value_name = wide(APP_NAME);
    unsafe {
        let mut hkey: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            key_path.as_ptr(),
            0,
            KEY_READ,
            &mut hkey,
        ) != ERROR_SUCCESS
        {
            return false;
        }
        let exists = RegQueryValueExW(
            hkey,
            value_name.as_ptr(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        ) == ERROR_SUCCESS;
        RegCloseKey(hkey);
        exists
    }
}

/// Включить автозапуск.
pub fn enable() -> Result<(), String> {
    let cmd = autostart_command().ok_or("Не удалось определить путь к программе")?;
    let key_path = wide(RUN_KEY);
    let value_name = wide(APP_NAME);
    let data = wide(&cmd);
    unsafe {
        let mut hkey: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            key_path.as_ptr(),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        ) != ERROR_SUCCESS
        {
            return Err("Не удалось открыть ключ реестра автозагрузки".to_string());
        }
        // Размер в байтах включая завершающий нуль (REG_SZ по UTF-16).
        let byte_len = (data.len() * std::mem::size_of::<u16>()) as u32;
        let res = RegSetValueExW(
            hkey,
            value_name.as_ptr(),
            0,
            REG_SZ,
            data.as_ptr() as *const u8,
            byte_len,
        );
        RegCloseKey(hkey);
        if res != ERROR_SUCCESS {
            return Err("Не удалось записать значение в реестр".to_string());
        }
    }
    Ok(())
}

/// Отключить автозапуск (отсутствие значения не считается ошибкой).
pub fn disable() -> Result<(), String> {
    let key_path = wide(RUN_KEY);
    let value_name = wide(APP_NAME);
    unsafe {
        let mut hkey: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            key_path.as_ptr(),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        ) != ERROR_SUCCESS
        {
            return Ok(());
        }
        let _ = RegDeleteValueW(hkey, value_name.as_ptr());
        RegCloseKey(hkey);
    }
    Ok(())
}
