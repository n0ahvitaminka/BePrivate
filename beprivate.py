import sys
import os
import json
import time
import struct
import ctypes
import ctypes.wintypes
import winreg
import psutil

# ==========================================================================
#  НИЗКОУРОВНЕВЫЙ СЛОЙ (без PySide6 — используется и агентом, и GUI)
# ==========================================================================

# Настройка системного Windows API (ctypes)
user32 = ctypes.windll.user32
kernel32 = ctypes.windll.kernel32

# Настройка типов для функций user32
user32.IsWindow.argtypes = [ctypes.wintypes.HWND]
user32.IsWindow.restype = ctypes.wintypes.BOOL

user32.IsWindowVisible.argtypes = [ctypes.wintypes.HWND]
user32.IsWindowVisible.restype = ctypes.wintypes.BOOL

user32.GetWindowTextW.argtypes = [ctypes.wintypes.HWND, ctypes.wintypes.LPWSTR, ctypes.c_int]
user32.GetWindowTextW.restype = ctypes.c_int

user32.GetWindowTextLengthW.argtypes = [ctypes.wintypes.HWND]
user32.GetWindowTextLengthW.restype = ctypes.c_int

user32.GetWindowThreadProcessId.argtypes = [ctypes.wintypes.HWND, ctypes.POINTER(ctypes.wintypes.DWORD)]
user32.GetWindowThreadProcessId.restype = ctypes.wintypes.DWORD

# Переименование заголовка окна (маскировка в Alt+Tab)
user32.SetWindowTextW.argtypes = [ctypes.wintypes.HWND, ctypes.wintypes.LPCWSTR]
user32.SetWindowTextW.restype = ctypes.wintypes.BOOL

# Проверка текущего статуса захвата окна (синхронизация при старте)
user32.GetWindowDisplayAffinity.argtypes = [ctypes.wintypes.HWND, ctypes.POINTER(ctypes.wintypes.DWORD)]
user32.GetWindowDisplayAffinity.restype = ctypes.wintypes.BOOL

# Настройка типов для функций управления памятью в kernel32
PROCESS_CREATE_THREAD = 0x0002
PROCESS_QUERY_INFORMATION = 0x0400
PROCESS_VM_OPERATION = 0x0008
PROCESS_VM_WRITE = 0x0020
PROCESS_VM_READ = 0x0010
PROCESS_ACCESS = PROCESS_CREATE_THREAD | PROCESS_QUERY_INFORMATION | PROCESS_VM_OPERATION | PROCESS_VM_WRITE | PROCESS_VM_READ

MEM_COMMIT = 0x1000
MEM_RESERVE = 0x2000
MEM_RELEASE = 0x8000
PAGE_EXECUTE_READWRITE = 0x40

kernel32.OpenProcess.argtypes = [ctypes.wintypes.DWORD, ctypes.wintypes.BOOL, ctypes.wintypes.DWORD]
kernel32.OpenProcess.restype = ctypes.wintypes.HANDLE

kernel32.VirtualAllocEx.argtypes = [ctypes.wintypes.HANDLE, ctypes.wintypes.LPVOID, ctypes.c_size_t, ctypes.wintypes.DWORD, ctypes.wintypes.DWORD]
kernel32.VirtualAllocEx.restype = ctypes.wintypes.LPVOID

kernel32.WriteProcessMemory.argtypes = [ctypes.wintypes.HANDLE, ctypes.wintypes.LPVOID, ctypes.wintypes.LPCVOID, ctypes.c_size_t, ctypes.POINTER(ctypes.c_size_t)]
kernel32.WriteProcessMemory.restype = ctypes.wintypes.BOOL

kernel32.CreateRemoteThread.argtypes = [ctypes.wintypes.HANDLE, ctypes.wintypes.LPVOID, ctypes.c_size_t, ctypes.wintypes.LPVOID, ctypes.wintypes.LPVOID, ctypes.wintypes.DWORD, ctypes.POINTER(ctypes.wintypes.DWORD)]
kernel32.CreateRemoteThread.restype = ctypes.wintypes.HANDLE

kernel32.WaitForSingleObject.argtypes = [ctypes.wintypes.HANDLE, ctypes.wintypes.DWORD]
kernel32.WaitForSingleObject.restype = ctypes.wintypes.DWORD

kernel32.VirtualFreeEx.argtypes = [ctypes.wintypes.HANDLE, ctypes.wintypes.LPVOID, ctypes.c_size_t, ctypes.wintypes.DWORD]
kernel32.VirtualFreeEx.restype = ctypes.wintypes.BOOL

kernel32.CloseHandle.argtypes = [ctypes.wintypes.HANDLE]
kernel32.CloseHandle.restype = ctypes.wintypes.BOOL

kernel32.GetModuleHandleW.argtypes = [ctypes.wintypes.LPCWSTR]
kernel32.GetModuleHandleW.restype = ctypes.wintypes.HMODULE

kernel32.GetProcAddress.argtypes = [ctypes.wintypes.HMODULE, ctypes.c_char_p]
kernel32.GetProcAddress.restype = ctypes.c_void_p

# Системные константы отображения окон
WDA_NONE = 0x00000000
WDA_EXCLUDEFROMCAPTURE = 0x00000011  # Исключение из захвата экрана DWM (Windows 10/11)


def build_shellcode(hwnd, func_addr, affinity_value):
    """Генерация x64 ассемблерного шеллкода для удаленного вызова системной функции"""
    hwnd_bytes = struct.pack("<Q", hwnd)
    func_bytes = struct.pack("<Q", func_addr)
    affinity_bytes = struct.pack("<Q", affinity_value)

    shellcode = bytearray()

    # 1. sub rsp, 28h (Резервирование теневого стека)
    shellcode.extend(b"\x48\x83\xec\x28")

    # 2. mov rcx, HWND (Первый аргумент)
    shellcode.extend(b"\x48\xb9")
    shellcode.extend(hwnd_bytes)

    # 3. mov rdx, AFFINITY (Второй аргумент)
    shellcode.extend(b"\x48\xba")
    shellcode.extend(affinity_bytes)

    # 4. mov rax, FUNC_ADDR (Адрес SetWindowDisplayAffinity)
    shellcode.extend(b"\x48\xb8")
    shellcode.extend(func_bytes)

    # 5. call rax
    shellcode.extend(b"\xff\xd0")

    # 6. add rsp, 28h (Восстановление стека)
    shellcode.extend(b"\x48\x83\xc4\x28")

    # 7. ret
    shellcode.extend(b"\xc3")

    return bytes(shellcode)


def inject_affinity_change(pid, hwnd, affinity_value):
    """Запись и исполнение шеллкода в памяти целевого процесса"""
    h_user32 = kernel32.GetModuleHandleW("user32.dll")
    if not h_user32:
        return False, "Не удалось получить доступ к user32.dll"

    func_addr = kernel32.GetProcAddress(h_user32, b"SetWindowDisplayAffinity")
    if not func_addr:
        return False, "Функция SetWindowDisplayAffinity не найдена"

    h_process = kernel32.OpenProcess(PROCESS_ACCESS, False, pid)
    if not h_process:
        return False, "Отказано в доступе к процессу. Запустите BePrivate от имени Администратора."

    try:
        shellcode = build_shellcode(hwnd, func_addr, affinity_value)
        shellcode_len = len(shellcode)

        remote_mem = kernel32.VirtualAllocEx(h_process, None, shellcode_len, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE)
        if not remote_mem:
            return False, "Не удалось выделить системную память в процессе."

        try:
            bytes_written = ctypes.c_size_t(0)
            write_ok = kernel32.WriteProcessMemory(h_process, remote_mem, shellcode, shellcode_len, ctypes.byref(bytes_written))
            if not write_ok or bytes_written.value != shellcode_len:
                return False, "Не удалось записать инструкции в память процесса."

            thread_id = ctypes.wintypes.DWORD(0)
            h_thread = kernel32.CreateRemoteThread(h_process, None, 0, remote_mem, None, 0, ctypes.byref(thread_id))
            if not h_thread:
                return False, "Операционная система или антивирус заблокировали создание удаленного потока."

            kernel32.WaitForSingleObject(h_thread, 5000)
            kernel32.CloseHandle(h_thread)

        finally:
            kernel32.VirtualFreeEx(h_process, remote_mem, 0, MEM_RELEASE)

    finally:
        kernel32.CloseHandle(h_process)

    return True, "Успешно"


def get_display_affinity(hwnd):
    """Чтение текущего статуса защиты окна от захвата экрана"""
    affinity = ctypes.wintypes.DWORD(0)
    if user32.GetWindowDisplayAffinity(hwnd, ctypes.byref(affinity)):
        return affinity.value
    return WDA_NONE


def read_window_title(hwnd):
    """Актуальное чтение текущего заголовка окна напрямую из системы"""
    length = user32.GetWindowTextLengthW(hwnd)
    if length <= 0:
        return ""
    buffer = ctypes.create_unicode_buffer(length + 1)
    user32.GetWindowTextW(hwnd, buffer, length + 1)
    return buffer.value


def make_neutral_title(process_name):
    """Формирование нейтрального заголовка окна на основе имени процесса"""
    if not process_name or process_name == "unknown.exe":
        return "Приложение"
    base = process_name.rsplit(".", 1)[0]
    return base.capitalize() if base else "Приложение"


def enumerate_windows():
    """Сканирование ОС на наличие открытых графических окон (без зависимостей от GUI)"""
    windows = []

    def win_enum_callback(hwnd, extra):
        if user32.IsWindowVisible(hwnd):
            length = user32.GetWindowTextLengthW(hwnd)
            if length > 0:
                title_buffer = ctypes.create_unicode_buffer(length + 1)
                user32.GetWindowTextW(hwnd, title_buffer, length + 1)
                title = title_buffer.value

                if title and title != "Program Manager" and title != "BePrivate":
                    pid = ctypes.c_ulong()
                    user32.GetWindowThreadProcessId(hwnd, ctypes.byref(pid))

                    try:
                        proc_name = psutil.Process(pid.value).name()
                    except Exception:
                        proc_name = "unknown.exe"

                    windows.append({
                        "hwnd": hwnd,
                        "pid": pid.value,
                        "title": title,
                        "process": proc_name,
                        "is_hidden": get_display_affinity(hwnd) == WDA_EXCLUDEFROMCAPTURE
                    })
        return True

    enum_windows_proc = ctypes.WINFUNCTYPE(ctypes.c_bool, ctypes.c_void_p, ctypes.c_void_p)
    user32.EnumWindows(enum_windows_proc(win_enum_callback), 0)
    return windows


# ==========================================================================
#  КОНФИГУРАЦИЯ (config.json) И АВТОЗАГРУЗКА (winreg)
# ==========================================================================

APP_NAME = "BePrivate"
RUN_KEY_PATH = r"Software\Microsoft\Windows\CurrentVersion\Run"


def get_base_dir():
    """Каталог программы: рядом с .exe (PyInstaller) или рядом со скриптом"""
    if getattr(sys, "frozen", False):
        return os.path.dirname(sys.executable)
    return os.path.dirname(os.path.abspath(__file__))


def get_config_path():
    return os.path.join(get_base_dir(), "config.json")


def load_config():
    """Чтение config.json. Возвращает словарь с ключом targets (список имён процессов)"""
    try:
        with open(get_config_path(), "r", encoding="utf-8") as f:
            data = json.load(f)
        if isinstance(data, dict):
            targets = data.get("targets", [])
            return {"targets": [str(t).lower() for t in targets if t]}
    except (FileNotFoundError, json.JSONDecodeError, OSError):
        pass
    return {"targets": []}


def save_config(cfg):
    try:
        with open(get_config_path(), "w", encoding="utf-8") as f:
            json.dump(cfg, f, ensure_ascii=False, indent=2)
        return True
    except OSError:
        return False


def get_target_set():
    return set(load_config().get("targets", []))


def add_target(process_name):
    cfg = load_config()
    p = process_name.lower()
    if p not in cfg["targets"]:
        cfg["targets"].append(p)
        save_config(cfg)


def remove_target(process_name):
    cfg = load_config()
    p = process_name.lower()
    if p in cfg["targets"]:
        cfg["targets"].remove(p)
        save_config(cfg)


def get_autostart_command():
    """Команда автозапуска агента с учётом .py и скомпилированного .exe"""
    if getattr(sys, "frozen", False):
        # Скомпилированный PyInstaller .exe
        return f'"{sys.executable}" --agent'

    # Чистый .py: запускаем через pythonw.exe (без консольного окна), если доступен
    python_exe = sys.executable
    pythonw = os.path.join(os.path.dirname(python_exe), "pythonw.exe")
    if os.path.exists(pythonw):
        python_exe = pythonw
    script = os.path.abspath(__file__)
    return f'"{python_exe}" "{script}" --agent'


def is_autostart_enabled():
    try:
        with winreg.OpenKey(winreg.HKEY_CURRENT_USER, RUN_KEY_PATH, 0, winreg.KEY_READ) as key:
            winreg.QueryValueEx(key, APP_NAME)
        return True
    except FileNotFoundError:
        return False
    except OSError:
        return False


def enable_autostart():
    with winreg.OpenKey(winreg.HKEY_CURRENT_USER, RUN_KEY_PATH, 0, winreg.KEY_SET_VALUE) as key:
        winreg.SetValueEx(key, APP_NAME, 0, winreg.REG_SZ, get_autostart_command())


def disable_autostart():
    try:
        with winreg.OpenKey(winreg.HKEY_CURRENT_USER, RUN_KEY_PATH, 0, winreg.KEY_SET_VALUE) as key:
            winreg.DeleteValue(key, APP_NAME)
    except FileNotFoundError:
        pass


# ==========================================================================
#  ФОНОВЫЙ АГЕНТ (консольный режим, без QApplication)
# ==========================================================================

def run_agent():
    """Лёгкий фоновый цикл: скрывает окна процессов из config.json"""
    try:
        while True:
            targets = get_target_set()
            if targets:
                for win in enumerate_windows():
                    if win["process"].lower() in targets:
                        hwnd = win["hwnd"]
                        # Применяем защиту от захвата только если её ещё нет
                        if get_display_affinity(hwnd) != WDA_EXCLUDEFROMCAPTURE:
                            inject_affinity_change(win["pid"], hwnd, WDA_EXCLUDEFROMCAPTURE)
                        # Постоянно удерживаем нейтральный заголовок в Alt+Tab
                        neutral = make_neutral_title(win["process"])
                        if read_window_title(hwnd) != neutral:
                            user32.SetWindowTextW(hwnd, neutral)
            time.sleep(2)  # Задержка для нулевой нагрузки на CPU
    except KeyboardInterrupt:
        pass


# Ранний выход в режиме агента — PySide6 не импортируется, память минимальна
if __name__ == "__main__" and "--agent" in sys.argv:
    run_agent()
    sys.exit(0)


# ==========================================================================
#  ГРАФИЧЕСКИЙ ИНТЕРФЕЙС (PySide6) — грузится только в обычном режиме
# ==========================================================================

from PySide6.QtCore import Qt, QSize, QTimer, Signal, QPropertyAnimation
from PySide6.QtWidgets import (
    QApplication, QMainWindow, QWidget, QVBoxLayout, QHBoxLayout,
    QLineEdit, QListWidget, QListWidgetItem, QPushButton, QLabel, QMessageBox,
    QStackedWidget, QGraphicsOpacityEffect
)
from PySide6.QtGui import QIcon, QPixmap, QPainter, QColor, QPen


def create_app_icon():
    """Программная отрисовка минималистичной контурной иконки 'зачеркнутый глаз'"""
    pixmap = QPixmap(64, 64)
    pixmap.fill(Qt.transparent)

    painter = QPainter(pixmap)
    painter.setRenderHint(QPainter.Antialiasing)

    pen = QPen(QColor("#FF5A1F"))
    pen.setWidth(4)
    pen.setCapStyle(Qt.RoundCap)
    pen.setJoinStyle(Qt.RoundJoin)
    painter.setPen(pen)
    painter.setBrush(Qt.NoBrush)

    # Контур глаза (миндалевидная форма из двух дуг)
    painter.drawArc(8, 20, 48, 32, 20 * 16, 140 * 16)
    painter.drawArc(8, 12, 48, 32, 200 * 16, 140 * 16)

    # Зрачок (контурный кружок по центру)
    painter.drawEllipse(26, 24, 12, 12)

    # Диагональная линия перечеркивания
    painter.drawLine(14, 50, 50, 14)

    painter.end()
    return QIcon(pixmap)


def create_settings_icon():
    """Контурная иконка настроек (ползунки) для кнопки 'Автоприменение'"""
    pixmap = QPixmap(48, 48)
    pixmap.fill(Qt.transparent)

    painter = QPainter(pixmap)
    painter.setRenderHint(QPainter.Antialiasing)

    pen = QPen(QColor("#E5E5EA"))
    pen.setWidth(3)
    pen.setCapStyle(Qt.RoundCap)
    painter.setPen(pen)

    # Две горизонтальные направляющие
    painter.drawLine(10, 18, 38, 18)
    painter.drawLine(10, 30, 38, 30)

    # Контурные ручки-регуляторы на направляющих
    painter.setBrush(QColor("#19191D"))
    painter.drawEllipse(27, 13, 10, 10)
    painter.drawEllipse(13, 25, 10, 10)

    painter.end()
    return QIcon(pixmap)


def create_back_icon():
    """Контурная иконка стрелки 'Назад'"""
    pixmap = QPixmap(48, 48)
    pixmap.fill(Qt.transparent)

    painter = QPainter(pixmap)
    painter.setRenderHint(QPainter.Antialiasing)

    pen = QPen(QColor("#E5E5EA"))
    pen.setWidth(3)
    pen.setCapStyle(Qt.RoundCap)
    pen.setJoinStyle(Qt.RoundJoin)
    painter.setPen(pen)

    painter.drawLine(16, 24, 34, 24)
    painter.drawLine(16, 24, 24, 16)
    painter.drawLine(16, 24, 24, 32)

    painter.end()
    return QIcon(pixmap)


class ToggleSwitch(QWidget):
    """Кастомный контурный переключатель (Toggle Switch) в стиле референса"""
    toggled = Signal(bool)

    def __init__(self, checked=False, parent=None):
        super().__init__(parent)
        self._checked = checked
        self.setFixedSize(48, 26)
        self.setCursor(Qt.PointingHandCursor)

    def isChecked(self):
        return self._checked

    def setChecked(self, value):
        value = bool(value)
        if value != self._checked:
            self._checked = value
            self.update()

    def mousePressEvent(self, event):
        self._checked = not self._checked
        self.update()
        self.toggled.emit(self._checked)
        super().mousePressEvent(event)

    def paintEvent(self, event):
        painter = QPainter(self)
        painter.setRenderHint(QPainter.Antialiasing)
        painter.setPen(Qt.NoPen)

        track_color = QColor("#FF5A1F") if self._checked else QColor("#2C2C32")
        painter.setBrush(track_color)
        painter.drawRoundedRect(0, 0, self.width(), self.height(), self.height() / 2, self.height() / 2)

        diameter = self.height() - 6
        x = self.width() - diameter - 3 if self._checked else 3
        painter.setBrush(QColor("#FFFFFF"))
        painter.drawEllipse(int(x), 3, diameter, diameter)
        painter.end()


class WindowItemWidget(QWidget):
    """Карточка активного окна на главной странице (ручное скрытие)"""
    def __init__(self, hwnd, pid, title, process_name, is_hidden, parent=None):
        super().__init__(parent)
        self.hwnd = hwnd
        self.pid = pid
        self.title = title
        self.process_name = process_name
        self.is_hidden_from_capture = is_hidden
        self.original_title = None  # Хранилище оригинального заголовка на время маскировки
        self.masked_title = None    # Нейтральный заголовок, который удерживаем поверх авто-обновлений приложения

        # Таймер удержания заголовка: приложения вроде Telegram сами переписывают
        # заголовок окна на имя контакта, поэтому нейтральное имя нужно переустанавливать
        self.title_keeper = QTimer(self)
        self.title_keeper.setInterval(400)
        self.title_keeper.timeout.connect(self.enforce_masked_title)

        layout = QHBoxLayout(self)
        layout.setContentsMargins(16, 12, 16, 12)
        layout.setSpacing(14)

        # Аватар с первой буквой (мягкий квадрат, контурный стиль)
        self.icon_label = QLabel()
        self.icon_label.setFixedSize(38, 38)
        self.icon_label.setAlignment(Qt.AlignCenter)

        first_letter = (process_name[0] if process_name else (title[0] if title else "P")).upper()
        self.icon_label.setText(first_letter)
        self.icon_label.setStyleSheet("""
            QLabel {
                background-color: #111112;
                color: #FF5A1F;
                font-weight: 600;
                font-size: 15px;
                border: 1px solid #2C2C32;
                border-radius: 8px;
            }
        """)
        layout.addWidget(self.icon_label)

        # Текстовый блок (заголовок окна + имя процесса)
        text_layout = QVBoxLayout()
        text_layout.setSpacing(3)

        display_title = title if len(title) <= 35 else title[:35] + "..."
        self.title_label = QLabel(display_title)
        self.title_label.setStyleSheet("font-weight: 600; color: #FFFFFF; font-size: 13px;")

        self.process_label = QLabel(process_name)
        self.process_label.setStyleSheet("color: #8E8E93; font-size: 11px;")

        text_layout.addWidget(self.title_label)
        text_layout.addWidget(self.process_label)
        layout.addLayout(text_layout)

        layout.addStretch()

        # Кнопка-переключатель статуса
        self.btn_toggle = QPushButton()
        self.btn_toggle.setFixedSize(108, 32)
        self.btn_toggle.setCursor(Qt.PointingHandCursor)
        self.btn_toggle.clicked.connect(self.toggle_privacy)
        self.update_button_style()

        layout.addWidget(self.btn_toggle)

    def update_button_style(self):
        if self.is_hidden_from_capture:
            self.btn_toggle.setText("Скрыто")
            self.btn_toggle.setStyleSheet("""
                QPushButton {
                    background-color: #FF5A1F;
                    color: #FFFFFF;
                    border: none;
                    border-radius: 6px;
                    font-size: 12px;
                }
                QPushButton:hover {
                    background-color: #FF723F;
                }
            """)
        else:
            self.btn_toggle.setText("Показывать")
            self.btn_toggle.setStyleSheet("""
                QPushButton {
                    background-color: transparent;
                    color: #8E8E93;
                    border: 1px solid #2C2C32;
                    border-radius: 6px;
                    font-size: 12px;
                }
                QPushButton:hover {
                    border: 1px solid #3E3E45;
                    color: #E5E5EA;
                }
            """)

    def toggle_privacy(self):
        target_affinity = WDA_EXCLUDEFROMCAPTURE if not self.is_hidden_from_capture else WDA_NONE

        # Инъекция прямого системного вызова
        success, message = inject_affinity_change(self.pid, self.hwnd, target_affinity)

        if not success:
            QMessageBox.warning(self, "Ошибка доступа", f"{message}\n\nВозможно, утилиту заблокировал защитник Windows.")
            return

        if not self.is_hidden_from_capture:
            # Активация режима: сохраняем оригинальный заголовок и маскируем его в Alt+Tab
            self.original_title = read_window_title(self.hwnd)
            self.masked_title = make_neutral_title(self.process_name)
            user32.SetWindowTextW(self.hwnd, self.masked_title)
            self.title_keeper.start()  # Удерживаем нейтральное имя поверх авто-обновлений
        else:
            # Деактивация режима: прекращаем удержание и восстанавливаем оригинал
            self.title_keeper.stop()
            if self.original_title is not None:
                user32.SetWindowTextW(self.hwnd, self.original_title)
                self.original_title = None
            self.masked_title = None

        self.is_hidden_from_capture = not self.is_hidden_from_capture
        self.update_button_style()

    def enforce_masked_title(self):
        """Периодически возвращает нейтральный заголовок, если приложение его перезаписало"""
        if not self.masked_title:
            return
        if not user32.IsWindow(self.hwnd):
            self.title_keeper.stop()
            return
        if read_window_title(self.hwnd) != self.masked_title:
            user32.SetWindowTextW(self.hwnd, self.masked_title)


class ConfigItemWidget(QWidget):
    """Карточка процесса на странице конфигурации автоприменения"""
    def __init__(self, process_name, subtitle, in_config, on_toggle, parent=None):
        super().__init__(parent)
        self.process_name = process_name
        self.subtitle = subtitle
        self.in_config = in_config
        self.on_toggle = on_toggle

        layout = QHBoxLayout(self)
        layout.setContentsMargins(16, 12, 16, 12)
        layout.setSpacing(14)

        self.icon_label = QLabel()
        self.icon_label.setFixedSize(38, 38)
        self.icon_label.setAlignment(Qt.AlignCenter)
        first_letter = (process_name[0] if process_name else "P").upper()
        self.icon_label.setText(first_letter)
        self.icon_label.setStyleSheet("""
            QLabel {
                background-color: #111112;
                color: #FF5A1F;
                font-weight: 600;
                font-size: 15px;
                border: 1px solid #2C2C32;
                border-radius: 8px;
            }
        """)
        layout.addWidget(self.icon_label)

        text_layout = QVBoxLayout()
        text_layout.setSpacing(3)

        name_label = QLabel(process_name)
        name_label.setStyleSheet("font-weight: 600; color: #FFFFFF; font-size: 13px;")

        sub = subtitle if len(subtitle) <= 35 else subtitle[:35] + "..."
        sub_label = QLabel(sub)
        sub_label.setStyleSheet("color: #8E8E93; font-size: 11px;")

        text_layout.addWidget(name_label)
        text_layout.addWidget(sub_label)
        layout.addLayout(text_layout)

        layout.addStretch()

        self.btn_toggle = QPushButton()
        self.btn_toggle.setFixedSize(108, 32)
        self.btn_toggle.setCursor(Qt.PointingHandCursor)
        self.btn_toggle.clicked.connect(self.handle_toggle)
        self.update_button_style()
        layout.addWidget(self.btn_toggle)

    def update_button_style(self):
        if self.in_config:
            self.btn_toggle.setText("В списке")
            self.btn_toggle.setStyleSheet("""
                QPushButton {
                    background-color: #FF5A1F;
                    color: #FFFFFF;
                    border: none;
                    border-radius: 6px;
                    font-size: 12px;
                }
                QPushButton:hover {
                    background-color: #FF723F;
                }
            """)
        else:
            self.btn_toggle.setText("Добавить")
            self.btn_toggle.setStyleSheet("""
                QPushButton {
                    background-color: transparent;
                    color: #8E8E93;
                    border: 1px solid #2C2C32;
                    border-radius: 6px;
                    font-size: 12px;
                }
                QPushButton:hover {
                    border: 1px solid #3E3E45;
                    color: #E5E5EA;
                }
            """)

    def handle_toggle(self):
        self.in_config = not self.in_config
        self.on_toggle(self.process_name, self.in_config)
        self.update_button_style()


LIST_STYLE = """
    QListWidget {
        background-color: transparent;
        border: none;
        outline: none;
    }
    QListWidget::item {
        background-color: #19191D;
        border: 1px solid #202024;
        border-radius: 8px;
        margin-bottom: 8px;
    }
    QListWidget::item:hover {
        border: 1px solid #2C2C32;
    }
"""

SEARCH_STYLE = """
    QLineEdit {
        background-color: transparent;
        border: 1px solid #2C2C32;
        border-radius: 6px;
        padding: 11px 14px;
        color: #E5E5EA;
        font-size: 13px;
    }
    QLineEdit:focus {
        border: 1px solid #FF5A1F;
    }
"""

ICON_BTN_STYLE = """
    QPushButton {
        background-color: transparent;
        border: 1px solid #2C2C32;
        border-radius: 6px;
    }
    QPushButton:hover {
        border: 1px solid #FF5A1F;
    }
"""


class BePrivateApp(QMainWindow):
    def __init__(self):
        super().__init__()
        self.setWindowTitle("BePrivate")
        self.setWindowIcon(create_app_icon())
        self.setMinimumSize(520, 650)
        self.setStyleSheet("background-color: #111112; color: #E5E5EA;")

        self.stack = QStackedWidget()
        self.setCentralWidget(self.stack)

        self.dashboard_page = self._build_dashboard()
        self.config_page = self._build_config_page()
        self.stack.addWidget(self.dashboard_page)
        self.stack.addWidget(self.config_page)

        self._page_anim = None
        self.refresh_windows()

    # ---------- Главная страница (Dashboard) ----------

    def _build_dashboard(self):
        page = QWidget()
        layout = QVBoxLayout(page)
        layout.setContentsMargins(24, 24, 24, 24)
        layout.setSpacing(18)

        header = QHBoxLayout()
        title_app = QLabel("BePrivate")
        title_app.setStyleSheet("font-size: 22px; font-weight: 600; color: #FFFFFF;")
        header.addWidget(title_app)
        header.addStretch()

        self.btn_settings = QPushButton()
        self.btn_settings.setIcon(create_settings_icon())
        self.btn_settings.setIconSize(QSize(22, 22))
        self.btn_settings.setFixedSize(36, 36)
        self.btn_settings.setCursor(Qt.PointingHandCursor)
        self.btn_settings.setToolTip("Автоприменение")
        self.btn_settings.setStyleSheet(ICON_BTN_STYLE)
        self.btn_settings.clicked.connect(self.open_config_page)
        header.addWidget(self.btn_settings)

        self.btn_refresh = QPushButton("Обновить")
        self.btn_refresh.setFixedSize(100, 36)
        self.btn_refresh.setCursor(Qt.PointingHandCursor)
        self.btn_refresh.setStyleSheet("""
            QPushButton {
                background-color: transparent;
                color: #E5E5EA;
                border: 1px solid #2C2C32;
                border-radius: 6px;
                padding: 8px 16px;
                font-size: 12px;
            }
            QPushButton:hover {
                border: 1px solid #FF5A1F;
                color: #FFFFFF;
            }
        """)
        self.btn_refresh.clicked.connect(self.refresh_windows)
        header.addWidget(self.btn_refresh)

        layout.addLayout(header)

        self.search_input = QLineEdit()
        self.search_input.setPlaceholderText("Поиск процесса или заголовка окна...")
        self.search_input.setStyleSheet(SEARCH_STYLE)
        self.search_input.textChanged.connect(self.filter_list)
        layout.addWidget(self.search_input)

        self.list_widget = QListWidget()
        self.list_widget.setSpacing(0)
        self.list_widget.setStyleSheet(LIST_STYLE)
        layout.addWidget(self.list_widget)

        return page

    def get_active_windows(self):
        return enumerate_windows()

    def refresh_windows(self):
        """Обновление списка активных окон на главной странице"""
        self.list_widget.clear()
        for win in self.get_active_windows():
            item = QListWidgetItem(self.list_widget)
            row_widget = WindowItemWidget(
                win["hwnd"], win["pid"], win["title"], win["process"], win["is_hidden"]
            )
            item.setSizeHint(QSize(0, 72))
            self.list_widget.addItem(item)
            self.list_widget.setItemWidget(item, row_widget)

    def filter_list(self, text):
        search_term = text.lower()
        for i in range(self.list_widget.count()):
            item = self.list_widget.item(i)
            widget = self.list_widget.itemWidget(item)
            if widget:
                match = (search_term in widget.title.lower() or
                         search_term in widget.process_name.lower())
                item.setHidden(not match)

    # ---------- Страница конфигурации автоприменения ----------

    def _build_config_page(self):
        page = QWidget()
        layout = QVBoxLayout(page)
        layout.setContentsMargins(24, 24, 24, 24)
        layout.setSpacing(18)

        header = QHBoxLayout()
        header.setSpacing(12)

        self.btn_back = QPushButton()
        self.btn_back.setIcon(create_back_icon())
        self.btn_back.setIconSize(QSize(22, 22))
        self.btn_back.setFixedSize(36, 36)
        self.btn_back.setCursor(Qt.PointingHandCursor)
        self.btn_back.setStyleSheet(ICON_BTN_STYLE)
        self.btn_back.clicked.connect(self.open_dashboard_page)
        header.addWidget(self.btn_back)

        title = QLabel("Автоприменение")
        title.setStyleSheet("font-size: 22px; font-weight: 600; color: #FFFFFF;")
        header.addWidget(title)
        header.addStretch()

        layout.addLayout(header)

        # Bento-карточка с переключателем автозапуска
        autostart_card = QWidget()
        autostart_card.setStyleSheet("""
            QWidget {
                background-color: #19191D;
                border: 1px solid #202024;
                border-radius: 8px;
            }
        """)
        card_layout = QHBoxLayout(autostart_card)
        card_layout.setContentsMargins(16, 14, 16, 14)
        card_layout.setSpacing(14)

        card_text = QVBoxLayout()
        card_text.setSpacing(3)
        card_title = QLabel("Запускать мониторинг при старте Windows")
        card_title.setStyleSheet("font-weight: 600; color: #FFFFFF; font-size: 13px; border: none;")
        card_title.setWordWrap(True)
        card_sub = QLabel("Фоновый агент скрывает процессы из списка автоматически")
        card_sub.setStyleSheet("color: #8E8E93; font-size: 11px; border: none;")
        card_sub.setWordWrap(True)
        card_text.addWidget(card_title)
        card_text.addWidget(card_sub)
        card_layout.addLayout(card_text)

        card_layout.addStretch()

        self.autostart_toggle = ToggleSwitch(is_autostart_enabled())
        self.autostart_toggle.toggled.connect(self.on_autostart_toggled)
        card_layout.addWidget(self.autostart_toggle, alignment=Qt.AlignVCenter)

        layout.addWidget(autostart_card)

        # Поиск для добавления процессов
        self.config_search = QLineEdit()
        self.config_search.setPlaceholderText("Поиск процесса для автоскрытия...")
        self.config_search.setStyleSheet(SEARCH_STYLE)
        self.config_search.textChanged.connect(self.filter_config_list)
        layout.addWidget(self.config_search)

        self.config_list = QListWidget()
        self.config_list.setSpacing(0)
        self.config_list.setStyleSheet(LIST_STYLE)
        layout.addWidget(self.config_list)

        return page

    def refresh_config_list(self):
        """Список процессов: настроенные в config + активные окна (дедуп по процессу)"""
        self.config_list.clear()
        targets = get_target_set()

        # Уникальные процессы активных окон с представительным заголовком
        running = {}
        for win in self.get_active_windows():
            p = win["process"].lower()
            if p not in running:
                running[p] = win["title"]

        # Сначала — уже добавленные (в т.ч. не запущенные), затем остальные активные
        procs = {}
        for p in targets:
            procs[p] = running.get(p, "не запущено")
        for p, subtitle in running.items():
            if p not in procs:
                procs[p] = subtitle

        for proc in sorted(procs):
            in_cfg = proc in targets
            item = QListWidgetItem(self.config_list)
            widget = ConfigItemWidget(proc, procs[proc], in_cfg, self.on_target_toggled)
            item.setSizeHint(QSize(0, 72))
            self.config_list.addItem(item)
            self.config_list.setItemWidget(item, widget)

    def filter_config_list(self, text):
        search_term = text.lower()
        for i in range(self.config_list.count()):
            item = self.config_list.item(i)
            widget = self.config_list.itemWidget(item)
            if widget:
                match = (search_term in widget.process_name.lower() or
                         search_term in widget.subtitle.lower())
                item.setHidden(not match)

    def on_target_toggled(self, process_name, add):
        if add:
            add_target(process_name)
        else:
            remove_target(process_name)

    def on_autostart_toggled(self, checked):
        try:
            if checked:
                enable_autostart()
            else:
                disable_autostart()
        except OSError as e:
            # Откатываем визуальное состояние при ошибке записи в реестр
            self.autostart_toggle.setChecked(not checked)
            QMessageBox.warning(self, "Ошибка автозапуска",
                                f"Не удалось изменить запись автозагрузки:\n{e}")

    # ---------- Навигация между страницами ----------

    def open_config_page(self):
        self.refresh_config_list()
        self._switch_page(1)

    def open_dashboard_page(self):
        self.refresh_windows()
        self._switch_page(0)

    def _switch_page(self, index):
        """Переключение страниц с плавным появлением (fade-in)"""
        self.stack.setCurrentIndex(index)
        widget = self.stack.currentWidget()

        effect = QGraphicsOpacityEffect(widget)
        widget.setGraphicsEffect(effect)

        anim = QPropertyAnimation(effect, b"opacity", self)
        anim.setDuration(200)
        anim.setStartValue(0.0)
        anim.setEndValue(1.0)
        anim.finished.connect(lambda: widget.setGraphicsEffect(None))
        anim.start()
        self._page_anim = anim  # удержание ссылки, чтобы анимация не была собрана GC


def run_gui():
    app = QApplication(sys.argv)
    window = BePrivateApp()
    window.show()
    sys.exit(app.exec())


if __name__ == "__main__":
    run_gui()
