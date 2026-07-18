//! Хранение конфигурации в %APPDATA%\Roaming\BePrivate\config.json.
//!
//! Формат: {"targets": ["telegram.exe", "..."]}
//! JSON пишется и читается минимальным собственным кодом, без внешних крейтов.

use std::fs;
use std::path::PathBuf;

const APP_DIR: &str = "BePrivate";
const CONFIG_FILE: &str = "config.json";

/// Каталог конфигурации: %APPDATA%\BePrivate (Roaming).
pub fn config_dir() -> Option<PathBuf> {
    // APPDATA всегда указывает на Roaming-профиль текущего пользователя.
    let appdata = std::env::var_os("APPDATA")?;
    let mut path = PathBuf::from(appdata);
    path.push(APP_DIR);
    Some(path)
}

/// Полный путь к config.json.
pub fn config_path() -> Option<PathBuf> {
    config_dir().map(|mut d| {
        d.push(CONFIG_FILE);
        d
    })
}

/// Список имён процессов для автоскрытия (в нижнем регистре, без дублей).
pub fn load_targets() -> Vec<String> {
    let Some(path) = config_path() else {
        return Vec::new();
    };
    let Ok(text) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    let mut targets = parse_targets(&text);
    // Нормализация: нижний регистр, без пустых, без дублей с сохранением порядка.
    targets.retain(|t| !t.is_empty());
    for t in targets.iter_mut() {
        *t = t.to_lowercase();
    }
    dedup_preserve_order(&mut targets);
    targets
}

/// Сохранить список целей, создав каталог при необходимости.
pub fn save_targets(targets: &[String]) -> std::io::Result<()> {
    let Some(dir) = config_dir() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "Переменная окружения APPDATA не найдена",
        ));
    };
    fs::create_dir_all(&dir)?;
    let mut path = dir;
    path.push(CONFIG_FILE);
    fs::write(path, serialize_targets(targets))
}

pub fn add_target(name: &str) {
    let name = name.to_lowercase();
    let mut targets = load_targets();
    if !targets.iter().any(|t| t == &name) {
        targets.push(name);
        let _ = save_targets(&targets);
    }
}

pub fn remove_target(name: &str) {
    let name = name.to_lowercase();
    let mut targets = load_targets();
    let before = targets.len();
    targets.retain(|t| t != &name);
    if targets.len() != before {
        let _ = save_targets(&targets);
    }
}

fn dedup_preserve_order(v: &mut Vec<String>) {
    let mut seen = std::collections::HashSet::new();
    v.retain(|item| seen.insert(item.clone()));
}

/// Сериализация в аккуратный JSON с отступами.
fn serialize_targets(targets: &[String]) -> String {
    let mut out = String::from("{\n  \"targets\": [");
    for (i, t) in targets.iter().enumerate() {
        if i == 0 {
            out.push('\n');
        }
        out.push_str("    ");
        out.push_str(&json_escape(t));
        if i + 1 < targets.len() {
            out.push(',');
        }
        out.push('\n');
    }
    if targets.is_empty() {
        out.push_str("]\n}\n");
    } else {
        out.push_str("  ]\n}\n");
    }
    out
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Минимальный парсер: извлекает строки из массива "targets".
/// Толерантен к форматированию; игнорирует прочие поля.
fn parse_targets(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    // Находим ключ "targets".
    let Some(key_pos) = text.find("\"targets\"") else {
        return Vec::new();
    };
    // Ищем открывающую скобку массива после двоеточия.
    let mut i = key_pos + "\"targets\"".len();
    while i < bytes.len() && bytes[i] != b'[' {
        if bytes[i] == b'}' {
            return Vec::new();
        }
        i += 1;
    }
    if i >= bytes.len() {
        return Vec::new();
    }
    i += 1; // за '['

    let mut result = Vec::new();
    while i < bytes.len() {
        match bytes[i] {
            b']' => break,
            b'"' => {
                // Читаем строку с учётом экранирования.
                let (s, next) = parse_string(bytes, i + 1);
                result.push(s);
                i = next;
            }
            _ => i += 1,
        }
    }
    result
}

/// Парсит содержимое строки, начиная с позиции после открывающей кавычки.
/// Возвращает (значение, индекс после закрывающей кавычки).
fn parse_string(bytes: &[u8], mut i: usize) -> (String, usize) {
    let mut buf = Vec::new();
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                i += 1;
                break;
            }
            b'\\' if i + 1 < bytes.len() => {
                i += 1;
                match bytes[i] {
                    b'"' => buf.push(b'"'),
                    b'\\' => buf.push(b'\\'),
                    b'/' => buf.push(b'/'),
                    b'n' => buf.push(b'\n'),
                    b'r' => buf.push(b'\r'),
                    b't' => buf.push(b'\t'),
                    b'u' => {
                        // \uXXXX — читаем 4 hex-цифры.
                        if i + 4 < bytes.len() {
                            let hex = &bytes[i + 1..i + 5];
                            if let Ok(hs) = std::str::from_utf8(hex) {
                                if let Ok(code) = u32::from_str_radix(hs, 16) {
                                    if let Some(c) = char::from_u32(code) {
                                        let mut tmp = [0u8; 4];
                                        buf.extend_from_slice(c.encode_utf8(&mut tmp).as_bytes());
                                    }
                                }
                            }
                            i += 4;
                        }
                    }
                    other => buf.push(other),
                }
                i += 1;
            }
            b => {
                buf.push(b);
                i += 1;
            }
        }
    }
    (String::from_utf8_lossy(&buf).into_owned(), i)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_simple_array() {
        let json = r#"{"targets": ["telegram.exe", "signal.exe"]}"#;
        assert_eq!(parse_targets(json), vec!["telegram.exe", "signal.exe"]);
    }

    #[test]
    fn parses_empty_array() {
        assert_eq!(parse_targets(r#"{"targets": []}"#), Vec::<String>::new());
    }

    #[test]
    fn parses_multiline_pretty_json() {
        let json = "{\n  \"targets\": [\n    \"a.exe\",\n    \"b.exe\"\n  ]\n}\n";
        assert_eq!(parse_targets(json), vec!["a.exe", "b.exe"]);
    }

    #[test]
    fn missing_key_yields_empty() {
        assert_eq!(parse_targets(r#"{"other": [1,2]}"#), Vec::<String>::new());
        assert_eq!(parse_targets("not json at all"), Vec::<String>::new());
    }

    #[test]
    fn handles_escaped_characters() {
        let json = r#"{"targets": ["a\"b.exe", "c\\d.exe"]}"#;
        assert_eq!(parse_targets(json), vec!["a\"b.exe", "c\\d.exe"]);
    }

    #[test]
    fn roundtrip_serialize_parse() {
        let input = vec!["telegram.exe".to_string(), "quote\".exe".to_string()];
        let text = serialize_targets(&input);
        assert_eq!(parse_targets(&text), input);
    }

    #[test]
    fn neutral_title_from_process() {
        use crate::winapi::make_neutral_title;
        assert_eq!(make_neutral_title("telegram.exe"), "Telegram");
        assert_eq!(make_neutral_title("Discord.exe"), "Discord");
        assert_eq!(make_neutral_title(""), "Приложение");
        assert_eq!(make_neutral_title("unknown.exe"), "Приложение");
    }
}
