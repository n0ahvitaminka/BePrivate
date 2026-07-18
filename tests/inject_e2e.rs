// E2E: запускаем notepad, применяем скрытие ЧЕРЕЗ реальный код инъекции из
// библиотеки, проверяем, что система подтверждает WDA_EXCLUDEFROMCAPTURE,
// затем снимаем защиту и проверяем возврат к WDA_NONE.
//
// Требует интерактивной сессии (создаётся окно). Помечен #[ignore], запуск:
//   cargo test --release --test inject_e2e -- --ignored --nocapture

use beprivate::inject;
use beprivate::winapi::{self, WDA_EXCLUDEFROMCAPTURE, WDA_NONE};

#[test]
#[ignore]
fn hide_and_show_notepad() {
    use std::process::Command;
    use std::thread::sleep;
    use std::time::Duration;

    let mut child = Command::new("notepad.exe").spawn().expect("запуск notepad");
    // Win11 Notepad может запускать реальное окно под другим PID, поэтому ищем
    // по имени процесса, а не по PID запущенного нами лаунчера.
    let mut target = None;
    for _ in 0..40 {
        sleep(Duration::from_millis(250));
        if let Some(w) = find_notepad_window() {
            target = Some(w);
            break;
        }
    }
    let (hwnd, pid) = target.expect("окно notepad не найдено");

    // До инъекции окно захватывается (WDA_NONE).
    assert_eq!(
        winapi::get_display_affinity(hwnd),
        WDA_NONE,
        "до инъекции ожидали WDA_NONE"
    );

    // Реальная инъекция.
    inject::set_affinity(pid, hwnd, WDA_EXCLUDEFROMCAPTURE).expect("инъекция скрытия");
    assert_eq!(
        winapi::get_display_affinity(hwnd),
        WDA_EXCLUDEFROMCAPTURE,
        "после инъекции окно должно быть исключено из захвата"
    );

    // Снятие защиты.
    inject::set_affinity(pid, hwnd, WDA_NONE).expect("инъекция показа");
    assert_eq!(
        winapi::get_display_affinity(hwnd),
        WDA_NONE,
        "после снятия окно снова захватывается"
    );

    let _ = child.kill();
}

fn find_notepad_window() -> Option<(isize, u32)> {
    winapi::enumerate_windows()
        .into_iter()
        .find(|w| w.process.eq_ignore_ascii_case("notepad.exe"))
        .map(|w| (w.hwnd, w.pid))
}
