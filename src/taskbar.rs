//! 任务栏透明：把内嵌的注入 DLL 送进 Explorer，再通过命名管道控制任务栏背景。
//!
//! Windows 11 的任务栏改由 XAML 绘制，`SetWindowCompositionAttribute` 对它没有效果，
//! 因此沿用 TranslucentTB 的思路：注入 DLL 借用 XAML 诊断接口，把任务栏背景层里的
//! `BackgroundFill` / `BackgroundStroke` 矩形的 Fill 换成全透明画刷；关闭开关或退出
//! 程序时再换回原来的画刷。Windows 10 的任务栏仍是传统窗口，继续走 Accent 接口。
//!
//! 注入后 DLL 会一直留在 Explorer 里（同名模块重复 LoadLibrary 不会再执行 DllMain），
//! 所以这里只负责「确保会话在、命令送达」，不负责卸载。

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::sys;

/// 由 build.rs 构建并内嵌的注入 DLL。
const TAP_DLL: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/memreduct_tap.dll"));

/// 与 DLL 里的服务端名称保持一致（后缀随注入逻辑一起升级）。
const PIPE_NAME: &str = "\\\\.\\pipe\\MemReductRSTap4";
const TASKBAR_CLASS: &str = "Shell_TrayWnd";

/// 失败后的重试间隔：Explorer 被拦截或诊断会话起不来时，不要每秒都尝试注入。
const RETRY_INTERVAL: Duration = Duration::from_secs(5);
/// 最多换多少代模块副本。登录早期注入失败的模块不会恢复，只能靠换新文件重来。
const MAX_GENERATIONS: u32 = 24;
/// 管道连接重试：DLL 里的诊断会话要过一小会儿才会建好管道。
const PIPE_ATTEMPTS: u32 = 6;
const PIPE_RETRY_DELAY: Duration = Duration::from_millis(100);

const PROCESS_CREATE_THREAD: u32 = 0x0002;
const PROCESS_VM_OPERATION: u32 = 0x0008;
const PROCESS_VM_WRITE: u32 = 0x0020;
const PROCESS_QUERY_INFORMATION: u32 = 0x0400;
const MEM_COMMIT: u32 = 0x1000;
const MEM_RESERVE: u32 = 0x2000;
const MEM_RELEASE: u32 = 0x8000;
const PAGE_READWRITE: u32 = 0x04;
const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const OPEN_EXISTING: u32 = 3;
const INVALID_HANDLE_VALUE: isize = -1;

#[link(name = "kernel32", kind = "raw-dylib")]
unsafe extern "system" {
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
    fn VirtualAllocEx(process: *mut c_void, address: *mut c_void, size: usize, kind: u32, protect: u32)
    -> *mut c_void;
    fn VirtualFreeEx(process: *mut c_void, address: *mut c_void, size: usize, kind: u32) -> i32;
    fn WriteProcessMemory(
        process: *mut c_void,
        address: *mut c_void,
        buffer: *const c_void,
        size: usize,
        written: *mut usize,
    ) -> i32;
    fn CreateRemoteThread(
        process: *mut c_void,
        attributes: *const c_void,
        stack: usize,
        start: *mut c_void,
        param: *mut c_void,
        flags: u32,
        id: *mut u32,
    ) -> *mut c_void;
    fn WaitForSingleObject(handle: *mut c_void, milliseconds: u32) -> u32;
    fn CloseHandle(handle: *mut c_void) -> i32;
    fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
    fn CreateFileW(
        name: *const u16,
        access: u32,
        share: u32,
        attributes: *const c_void,
        disposition: u32,
        flags: u32,
        template: *mut c_void,
    ) -> *mut c_void;
    fn ReadFile(handle: *mut c_void, buffer: *mut u8, size: u32, read: *mut u32, overlapped: *mut c_void) -> i32;
    fn WriteFile(handle: *mut c_void, buffer: *const u8, size: u32, written: *mut u32, overlapped: *mut c_void) -> i32;
}

#[link(name = "user32", kind = "raw-dylib")]
unsafe extern "system" {
    fn FindWindowW(class: *const u16, title: *const u16) -> *mut c_void;
    fn GetWindowThreadProcessId(hwnd: *mut c_void, pid: *mut u32) -> u32;
}

struct State {
    /// 已注入的 Explorer 任务栏进程；0 表示当前还没有可用会话。
    pid: u32,
    /// 下一次注入用第几代模块副本。同一路径加载过就不会再执行 DllMain，
    /// 所以每次重试都要换一代。
    generation: u32,
    /// 当前进程里的会话是否已经建好（管道应答过）。
    session: bool,
    /// 最近一次成功下发的状态；`None` 表示上次没送达，需要重试。
    applied: Option<bool>,
    last_attempt: Option<Instant>,
}

static STATE: Mutex<State> = Mutex::new(State {
    pid: 0,
    generation: 0,
    session: false,
    applied: None,
    last_attempt: None,
});

/// Windows 11（22000 起）的任务栏由 XAML 绘制，只能靠注入修改。
fn needs_injection() -> bool {
    sys::windows_build() >= 22000
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 取出内嵌 DLL 落盘，返回本次要注入的文件路径。
///
/// 文件名带内容哈希和第几代：升级后是新文件，不会被 Explorer 已加载的旧文件锁住；
/// 同一路径的模块一旦加载过，再 `LoadLibrary` 不会重新执行 DllMain，所以要换一代
/// 才能重新建立诊断会话（登录早期注入失败后只能靠这个恢复）。
fn dll_path(generation: u32) -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from)?;
    let directory = base.join("Mem Reduct RS");

    std::fs::create_dir_all(&directory).ok()?;

    let mut hash: u64 = 0xCBF2_9CE4_8422_2325;

    for byte in TAP_DLL {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
    }

    let path = directory.join(format!("tap-{hash:016x}-{generation}.dll"));

    if !path.is_file() {
        std::fs::write(&path, TAP_DLL).ok()?;
    }

    Some(path)
}

/// 当前任务栏窗口所属进程（Explorer）。
fn taskbar_pid() -> Option<u32> {
    unsafe {
        let class = wide(TASKBAR_CLASS);
        let hwnd = FindWindowW(class.as_ptr(), std::ptr::null());

        if hwnd.is_null() {
            return None;
        }

        let mut pid: u32 = 0;

        GetWindowThreadProcessId(hwnd, &mut pid);

        (pid != 0).then_some(pid)
    }
}

/// 把第 `generation` 代 DLL 注入目标进程：远程 `LoadLibraryW`，DllMain 会自己起线程
/// 接上 XAML 诊断。
fn inject(pid: u32, generation: u32) -> bool {
    let Some(path) = dll_path(generation) else {
        return false;
    };

    let Some(path) = path.to_str() else {
        return false;
    };

    let text = wide(path);
    let bytes = text.len() * std::mem::size_of::<u16>();
    let kernel32 = wide("kernel32.dll");

    unsafe {
        let process = OpenProcess(
            PROCESS_CREATE_THREAD | PROCESS_VM_OPERATION | PROCESS_VM_WRITE | PROCESS_QUERY_INFORMATION,
            0,
            pid,
        );

        if process.is_null() {
            return false;
        }

        let mut injected = false;
        let remote = VirtualAllocEx(process, std::ptr::null_mut(), bytes, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);

        if !remote.is_null() {
            let mut written: usize = 0;

            let copied = WriteProcessMemory(process, remote, text.as_ptr() as *const c_void, bytes, &mut written) != 0;

            if copied {
                let module = GetModuleHandleW(kernel32.as_ptr());
                let load = if module.is_null() {
                    std::ptr::null_mut()
                } else {
                    GetProcAddress(module, c"LoadLibraryW".as_ptr() as *const u8)
                };

                if !load.is_null() {
                    let thread = CreateRemoteThread(
                        process,
                        std::ptr::null(),
                        0,
                        load,
                        remote,
                        0,
                        std::ptr::null_mut(),
                    );

                    if !thread.is_null() {
                        WaitForSingleObject(thread, 5000);
                        CloseHandle(thread);
                        injected = true;
                    }
                }
            }

            VirtualFreeEx(process, remote, 0, MEM_RELEASE);
        }

        CloseHandle(process);

        injected
    }
}

/// 向 DLL 的管道服务下发命令，返回应答是否成功。
fn pipe_command(enabled: bool) -> bool {
    let name = wide(PIPE_NAME);
    let command = if enabled { b'1' } else { b'0' };

    for _ in 0..PIPE_ATTEMPTS {
        unsafe {
            let pipe = CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            );

            if !pipe.is_null() && pipe as isize != INVALID_HANDLE_VALUE {
                let mut written: u32 = 0;
                let mut read: u32 = 0;
                let mut answer: u8 = 0;

                let sent = WriteFile(pipe, &command, 1, &mut written, std::ptr::null_mut()) != 0
                    && ReadFile(pipe, &mut answer, 1, &mut read, std::ptr::null_mut()) != 0
                    && read == 1
                    && answer == b'K';

                CloseHandle(pipe);

                return sent;
            }
        }

        std::thread::sleep(PIPE_RETRY_DELAY);
    }

    false
}

/// 确保会话存在并下发命令。
fn apply(state: &mut State, enabled: bool) {
    if !needs_injection() {
        sys::set_taskbar_transparent(enabled);
        state.applied = Some(enabled);

        return;
    }

    state.last_attempt = Some(Instant::now());

    let Some(pid) = taskbar_pid() else {
        state.pid = 0;
        state.session = false;
        state.applied = None;

        return;
    };

    // Explorer 重启后是全新的 XAML 会话，模块代数也要从头算
    if pid != state.pid {
        state.pid = 0;
        state.generation = 0;
        state.session = false;
        state.applied = None;
    }

    // 会话已在，直接把命令送过去
    if state.session && state.pid == pid {
        if pipe_command(enabled) {
            state.applied = Some(enabled);

            return;
        }

        // 管道断了：会话已失效，换一代重新注入
        state.session = false;
        state.applied = None;
    }

    if state.generation >= MAX_GENERATIONS {
        return;
    }

    let generation = state.generation;

    state.generation = generation + 1;

    if !inject(pid, generation) {
        return;
    }

    state.pid = pid;

    if pipe_command(enabled) {
        state.session = true;
        state.applied = Some(enabled);
    } else {
        // 这一代模块没能建立会话（例如登录早期任务栏 XAML 还没就绪），
        // 它以后也不会成功，下次重试会用新的一代。
        state.applied = None;
    }
}

/// 切换任务栏透明。失败不报错，`sync` 会按 `RETRY_INTERVAL` 继续重试。
pub fn set(enabled: bool) {
    let Ok(mut state) = STATE.lock() else {
        return;
    };

    apply(&mut state, enabled);
}

/// 每秒调用一次：Explorer 重启或上次下发失败时重新注入并下发。
pub fn sync(enabled: bool) {
    if !needs_injection() {
        return;
    }

    let Ok(mut state) = STATE.lock() else {
        return;
    };

    if state.applied == Some(enabled) {
        // 关闭状态无需跟踪；开启状态还要求任务栏进程没换过
        if !enabled || (state.pid != 0 && Some(state.pid) == taskbar_pid()) {
            return;
        }
    }

    if let Some(last) = state.last_attempt {
        if last.elapsed() < RETRY_INTERVAL {
            return;
        }
    }

    apply(&mut state, enabled);
}

/// 退出前恢复系统默认外观。
pub fn shutdown() {
    let Ok(mut state) = STATE.lock() else {
        return;
    };

    // 没有可用会话时不要为了恢复再去注入
    if state.session && state.applied == Some(true) {
        apply(&mut state, false);
    }
}
