// Без консольного окна в обычном (GUI) режиме. Агент тоже не пишет в консоль.
#![windows_subsystem = "windows"]

use beprivate::{agent, gui};

fn main() {
    // Строгий разбор аргументов: --agent запускает фоновый режим и ничего больше
    // (фикс широкого `"--agent" in argv` из Python-версии).
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--agent") {
        agent::run();
        return;
    }
    gui::run();
}
