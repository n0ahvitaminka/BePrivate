//! Фоновый агент: без GUI, следит за процессами из config.json и
//! автоматически скрывает их окна от захвата экрана.
//!
//! Инъекция в каждое окно применяется один раз (пока affinity держится).
//! Если инъекция провалилась (нет прав) — окно уходит в бэкофф, чтобы агент
//! не долбил чужую память каждые 2 секунды (фикс из ревью Python-версии).

use std::collections::HashMap;
use std::thread;
use std::time::{Duration, Instant};

use crate::config;
use crate::inject;
use crate::winapi::{self, WDA_EXCLUDEFROMCAPTURE};

const POLL: Duration = Duration::from_secs(2);
/// Пауза перед повторной попыткой инъекции в окно, где она уже не удалась.
const RETRY_BACKOFF: Duration = Duration::from_secs(60);

pub fn run() {
    // hwnd -> момент, до которого повторять инъекцию не стоит.
    let mut failed: HashMap<isize, Instant> = HashMap::new();

    loop {
        let targets = config::load_targets();
        if !targets.is_empty() {
            let windows = winapi::enumerate_windows();
            let live: std::collections::HashSet<isize> =
                windows.iter().map(|w| w.hwnd).collect();

            // Чистим бэкофф от закрытых окон, чтобы карта не росла.
            failed.retain(|hwnd, _| live.contains(hwnd));

            for win in windows {
                if !targets.iter().any(|t| t == &win.process) {
                    continue;
                }

                // Применяем защиту, только если её ещё нет.
                if winapi::get_display_affinity(win.hwnd) != WDA_EXCLUDEFROMCAPTURE {
                    // Уважаем бэкофф после недавней неудачи.
                    if let Some(until) = failed.get(&win.hwnd) {
                        if Instant::now() < *until {
                            continue;
                        }
                    }
                    match inject::set_affinity(win.pid, win.hwnd, WDA_EXCLUDEFROMCAPTURE) {
                        Ok(()) => {
                            failed.remove(&win.hwnd);
                        }
                        Err(_) => {
                            failed.insert(win.hwnd, Instant::now() + RETRY_BACKOFF);
                            // Заголовок не трогаем — окно всё равно видно в захвате.
                            continue;
                        }
                    }
                }

                // Удерживаем нейтральный заголовок поверх авто-обновлений приложения.
                let neutral = winapi::make_neutral_title(&win.process);
                if winapi::read_window_title(win.hwnd) != neutral {
                    winapi::set_window_title(win.hwnd, &neutral);
                }
            }
        }

        thread::sleep(POLL);
    }
}
