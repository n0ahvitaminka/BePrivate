//! Удалённое применение SetWindowDisplayAffinity к чужому окну.
//!
//! Windows не даёт менять display-affinity чужого окна снаружи, поэтому в целевой
//! процесс записывается короткий x64-шеллкод, вызывающий функцию изнутри.
//!
//! Все системные ресурсы (память в чужом процессе, дескрипторы) освобождаются
//! через RAII-guard'ы — даже при раннем возврате по ошибке (фикс утечки памяти
//! из Python-версии).

use std::ffi::c_void;

use windows_sys::Win32::Foundation::{CloseHandle, FALSE, HANDLE};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
use windows_sys::Win32::System::Memory::{
    VirtualAllocEx, VirtualFreeEx, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE,
};
use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
use windows_sys::Win32::System::Threading::{
    CreateRemoteThread, OpenProcess, WaitForSingleObject, PROCESS_CREATE_THREAD,
    PROCESS_QUERY_INFORMATION, PROCESS_VM_OPERATION, PROCESS_VM_READ, PROCESS_VM_WRITE,
};

/// Максимальное ожидание удалённого потока. SetWindowDisplayAffinity
/// отрабатывает мгновенно; таймаут защищает GUI/агент от вечного зависания,
/// если поток по какой-то причине не завершился.
const REMOTE_WAIT_MS: u32 = 5000;

use crate::winapi;

/// RAII: закрывает дескриптор при выходе из области видимости.
struct HandleGuard(HANDLE);
impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CloseHandle(self.0) };
        }
    }
}

/// RAII: освобождает память, выделенную в удалённом процессе.
struct RemoteMem {
    process: HANDLE,
    addr: *mut c_void,
}
impl Drop for RemoteMem {
    fn drop(&mut self) {
        if !self.addr.is_null() {
            unsafe { VirtualFreeEx(self.process, self.addr, 0, MEM_RELEASE) };
        }
    }
}

/// Собирает x64-шеллкод: вызывает func_addr(hwnd, affinity) по x64-конвенции.
fn build_shellcode(hwnd: u64, func_addr: u64, affinity: u64) -> Vec<u8> {
    let mut sc = Vec::with_capacity(40);
    // sub rsp, 28h — резерв теневого пространства + выравнивание стека
    sc.extend_from_slice(&[0x48, 0x83, 0xEC, 0x28]);
    // mov rcx, hwnd
    sc.extend_from_slice(&[0x48, 0xB9]);
    sc.extend_from_slice(&hwnd.to_le_bytes());
    // mov rdx, affinity
    sc.extend_from_slice(&[0x48, 0xBA]);
    sc.extend_from_slice(&affinity.to_le_bytes());
    // mov rax, func_addr
    sc.extend_from_slice(&[0x48, 0xB8]);
    sc.extend_from_slice(&func_addr.to_le_bytes());
    // call rax
    sc.extend_from_slice(&[0xFF, 0xD0]);
    // add rsp, 28h
    sc.extend_from_slice(&[0x48, 0x83, 0xC4, 0x28]);
    // ret
    sc.push(0xC3);
    sc
}

/// Применяет affinity к окну через инъекцию в процесс `pid`.
///
/// Перед инъекцией проверяет, что окно всё ещё живо и принадлежит именно этому
/// PID — это закрывает гонку, когда окно закрылось, а PID переиспользован ОС
/// (фикс из ревью Python-версии).
pub fn set_affinity(pid: u32, hwnd: isize, affinity: u32) -> Result<(), String> {
    // Защита от гонки hwnd/pid.
    if !winapi::is_window(hwnd) {
        return Err("Окно больше не существует".to_string());
    }
    if winapi::window_pid(hwnd) != pid {
        return Err("Окно принадлежит другому процессу (PID переиспользован)".to_string());
    }

    unsafe {
        // Адрес SetWindowDisplayAffinity в user32 одинаков во всех процессах
        // (system DLL грузится по фиксированному для сессии базовому адресу).
        let user32 = GetModuleHandleA(c"user32.dll".as_ptr().cast());
        if user32.is_null() {
            return Err("Не удалось получить доступ к user32.dll".to_string());
        }
        let func = GetProcAddress(user32, c"SetWindowDisplayAffinity".as_ptr().cast());
        let Some(func) = func else {
            return Err("Функция SetWindowDisplayAffinity не найдена".to_string());
        };
        let func_addr = func as usize as u64;

        let access = PROCESS_CREATE_THREAD
            | PROCESS_QUERY_INFORMATION
            | PROCESS_VM_OPERATION
            | PROCESS_VM_WRITE
            | PROCESS_VM_READ;
        let process = OpenProcess(access, FALSE, pid);
        if process.is_null() {
            return Err(
                "Отказано в доступе к процессу. Запустите BePrivate от имени администратора."
                    .to_string(),
            );
        }
        let _process_guard = HandleGuard(process);

        let shellcode = build_shellcode(hwnd as u64, func_addr, affinity as u64);
        let len = shellcode.len();

        let addr = VirtualAllocEx(
            process,
            std::ptr::null(),
            len,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_EXECUTE_READWRITE,
        );
        if addr.is_null() {
            return Err("Не удалось выделить память в целевом процессе".to_string());
        }
        // С этого момента память освободится при любом выходе.
        let mem = RemoteMem { process, addr };

        let mut written: usize = 0;
        let ok = windows_sys::Win32::System::Diagnostics::Debug::WriteProcessMemory(
            process,
            mem.addr,
            shellcode.as_ptr() as *const c_void,
            len,
            &mut written,
        );
        if ok == FALSE || written != len {
            return Err("Не удалось записать инструкции в память процесса".to_string());
        }

        let mut thread_id: u32 = 0;
        let thread = CreateRemoteThread(
            process,
            std::ptr::null(),
            0,
            Some(std::mem::transmute::<
                *mut c_void,
                unsafe extern "system" fn(*mut c_void) -> u32,
            >(mem.addr)),
            std::ptr::null(),
            0,
            &mut thread_id,
        );
        if thread.is_null() {
            return Err(
                "ОС или антивирус заблокировали создание удалённого потока".to_string(),
            );
        }
        let _thread_guard = HandleGuard(thread);

        // Ждём завершения шеллкода, чтобы память не освободилась раньше времени,
        // но с таймаутом — иначе зависший поток заморозил бы GUI/агент.
        if WaitForSingleObject(thread, REMOTE_WAIT_MS) == WAIT_TIMEOUT {
            // Поток ещё жив и может обращаться к выделенной памяти — освобождать
            // её нельзя. Осознанно "утекаем" эти байты, лишь бы не спровоцировать
            // падение чужого процесса.
            std::mem::forget(mem);
            return Err("Целевой процесс не ответил вовремя".to_string());
        }

        Ok(())
        // Здесь _thread_guard, mem, _process_guard освобождаются по порядку.
    }
}
