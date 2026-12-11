//! Windows NT 内核调用层：内存指标采集、系统缓存清理、提权与自启动。
//!
//! 掩码语义与 Mem Reduct 3.5.x 保持一致（见 `REDUCT_*`）。

#![allow(non_camel_case_types)]

use std::ffi::c_void;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::ptr::null_mut;

// ---------------------------------------------------------------- 掩码定义

pub const MASK_WORKINGSET: u8 = 0x01;
pub const MASK_SYSTEM_FILE_CACHE: u8 = 0x02;
pub const MASK_STANDBY_PRIORITY0: u8 = 0x04;
pub const MASK_STANDBY_LIST: u8 = 0x08;
pub const MASK_MODIFIED_LIST: u8 = 0x10;
pub const MASK_COMBINE_LISTS: u8 = 0x20;
pub const MASK_REGISTRY_CACHE: u8 = 0x40;
pub const MASK_MODIFIED_FILE_CACHE: u8 = 0x80;

pub const MASK_ALL: u8 = 0xFF;
/// 默认不包含「已修改文件缓存」：它会对每个卷执行 FlushFileBuffers，
/// 慢速磁盘或可移动介质上会让清理明显变慢，需要时可在设置里手动勾选。
pub const MASK_DEFAULT: u8 =
    MASK_WORKINGSET | MASK_SYSTEM_FILE_CACHE | MASK_STANDBY_PRIORITY0 | MASK_COMBINE_LISTS | MASK_REGISTRY_CACHE;
/// 可能让系统短暂卡顿的两项，自动清理默认排除。
pub const MASK_FREEZES: u8 = MASK_STANDBY_LIST | MASK_MODIFIED_LIST;

pub const REGIONS: [(u8, &str); 8] = [
    (MASK_WORKINGSET, "工作集"),
    (MASK_SYSTEM_FILE_CACHE, "系统文件缓存"),
    (MASK_MODIFIED_FILE_CACHE, "已修改文件缓存"),
    (MASK_MODIFIED_LIST, "已修改页面列表 *"),
    (MASK_STANDBY_LIST, "待机列表 *"),
    (MASK_STANDBY_PRIORITY0, "待机列表（无优先级）"),
    (MASK_REGISTRY_CACHE, "注册表缓存 (8.1+)"),
    (MASK_COMBINE_LISTS, "内存列表合并 (10+)"),
];

// ---------------------------------------------------------- SYSTEM_INFORMATION_CLASS

const SYSTEM_PERFORMANCE_INFORMATION: u32 = 2;
const SYSTEM_PAGEFILE_INFORMATION: u32 = 18;
const SYSTEM_FILECACHE_INFORMATION: u32 = 21;
const SYSTEM_MEMORY_LIST_INFORMATION: u32 = 80;
const SYSTEM_FILECACHE_INFORMATION_EX: u32 = 81;
const SYSTEM_COMBINE_PHYSICAL_MEMORY_INFORMATION: u32 = 130;
const SYSTEM_REGISTRY_RECONCILIATION_INFORMATION: u32 = 155;

const MEMORY_EMPTY_WORKING_SETS: i32 = 2;
const MEMORY_FLUSH_MODIFIED_LIST: i32 = 3;
const MEMORY_PURGE_STANDBY_LIST: i32 = 4;
const MEMORY_PURGE_LOW_PRIORITY_STANDBY_LIST: i32 = 5;

// ---------------------------------------------------------------- 结构与常量

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MemoryStatusEx {
    length: u32,
    memory_load: u32,
    total_physical: u64,
    available_physical: u64,
    total_page_file: u64,
    available_page_file: u64,
    total_virtual: u64,
    available_virtual: u64,
    available_extended_virtual: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SystemInfo {
    oem_id: u32,
    page_size: u32,
    minimum_application_address: usize,
    maximum_application_address: usize,
    active_processor_mask: usize,
    number_of_processors: u32,
    processor_type: u32,
    allocation_granularity: u32,
    processor_level: u16,
    processor_revision: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SystemTimeInfo {
    year: u16,
    month: u16,
    day_of_week: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    milliseconds: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SystemPerformanceInformation {
    idle_process_time: i64,
    io_read_transfer_count: i64,
    io_write_transfer_count: i64,
    io_other_transfer_count: i64,
    io_read_operation_count: u32,
    io_write_operation_count: u32,
    io_other_operation_count: u32,
    available_pages: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SystemFileCacheInformation {
    current_size: usize,
    peak_size: usize,
    page_fault_count: u32,
    minimum_working_set: usize,
    maximum_working_set: usize,
    current_size_including_transition: usize,
    peak_size_including_transition: usize,
    transition_repurpose_count: u32,
    flags: u32,
}

const _: () = assert!(std::mem::size_of::<SystemFileCacheInformation>() == 64);

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct UnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: *mut u16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SystemPageFileInformation {
    next_entry_offset: u32,
    total_size: u32,
    total_in_use: u32,
    peak_usage: u32,
    page_file_name: UnicodeString,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MemoryCombineInformationEx {
    handle: *mut c_void,
    pages_to_combine: usize,
    flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Luid {
    low_part: u32,
    high_part: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct TokenPrivileges {
    privilege_count: u32,
    luid: Luid,
    attributes: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct TokenElevation {
    token_is_elevated: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct OsVersionInfo {
    size: u32,
    major: u32,
    minor: u32,
    build: u32,
    platform_id: u32,
    csd_version: [u16; 128],
}

#[repr(C)]
struct AccentPolicy {
    state: i32,
    flags: i32,
    gradient_color: u32,
    animation_id: i32,
}

#[repr(C)]
struct WindowCompositionAttributeData {
    attribute: u32,
    data: *mut c_void,
    size: usize,
}

const TOKEN_QUERY: u32 = 0x0008;
const TOKEN_ADJUST_PRIVILEGES: u32 = 0x0020;
const TOKEN_ELEVATION_CLASS: u32 = 20;
const SE_PRIVILEGE_ENABLED: u32 = 0x0002;

const HKEY_CURRENT_USER: usize = 0x8000_0001;
const KEY_QUERY_VALUE: u32 = 0x0001;
const KEY_SET_VALUE: u32 = 0x0002;
const REG_SZ: u32 = 1;
const ERROR_ALREADY_EXISTS: u32 = 183;
const ERROR_NOT_ALL_ASSIGNED: u32 = 1300;

const GENERIC_WRITE: u32 = 0x4000_0000;
const FILE_SHARE_READ: u32 = 0x0000_0001;
const FILE_SHARE_WRITE: u32 = 0x0000_0002;
const OPEN_EXISTING: u32 = 3;

const SW_SHOWNORMAL: i32 = 1;
const SW_RESTORE: i32 = 9;

pub const MB_OK: u32 = 0x0000_0000;
pub const MB_ICONWARNING: u32 = 0x0000_0030;
pub const MB_ICONINFORMATION: u32 = 0x0000_0040;
pub const MB_TOPMOST: u32 = 0x0004_0000;

#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    fn NtQuerySystemInformation(class: u32, info: *mut c_void, length: u32, returned: *mut u32) -> i32;
    fn NtSetSystemInformation(class: u32, info: *const c_void, length: u32) -> i32;
    fn RtlGetVersion(version: *mut OsVersionInfo) -> i32;
}

#[link(name = "kernel32", kind = "raw-dylib")]
unsafe extern "system" {
    fn GetLastError() -> u32;
    fn CreateMutexW(attributes: *const c_void, initial_owner: i32, name: *const u16) -> *mut c_void;
    fn GetCurrentProcess() -> *mut c_void;
    fn CloseHandle(handle: *mut c_void) -> i32;
    fn FindFirstVolumeW(name: *mut u16, size: u32) -> *mut c_void;
    fn FindNextVolumeW(handle: *mut c_void, name: *mut u16, size: u32) -> i32;
    fn FindVolumeClose(handle: *mut c_void) -> i32;
    fn GlobalMemoryStatusEx(buffer: *mut MemoryStatusEx) -> i32;
    fn GetLocalTime(time: *mut SystemTimeInfo);
    fn GetSystemInfo(info: *mut SystemInfo);
    fn CreateFileW(
        name: *const u16,
        access: u32,
        share: u32,
        attributes: *const c_void,
        disposition: u32,
        flags: u32,
        template: *mut c_void,
    ) -> *mut c_void;
    fn FlushFileBuffers(handle: *mut c_void) -> i32;
    fn GetProcessHeap() -> *mut c_void;
    fn HeapCompact(heap: *mut c_void, flags: u32) -> usize;
}

#[link(name = "advapi32", kind = "raw-dylib")]
unsafe extern "system" {
    fn OpenProcessToken(process: *mut c_void, access: u32, token: *mut *mut c_void) -> i32;
    fn GetTokenInformation(token: *mut c_void, class: u32, info: *mut c_void, length: u32, returned: *mut u32) -> i32;
    fn LookupPrivilegeValueW(system: *const u16, name: *const u16, luid: *mut Luid) -> i32;
    fn AdjustTokenPrivileges(
        token: *mut c_void,
        disable_all: i32,
        new_state: *const TokenPrivileges,
        length: u32,
        previous: *mut c_void,
        returned: *mut u32,
    ) -> i32;
    fn RegOpenKeyExW(key: usize, subkey: *const u16, options: u32, access: u32, result: *mut usize) -> i32;
    fn RegCreateKeyExW(
        key: usize,
        subkey: *const u16,
        reserved: u32,
        class: *const u16,
        options: u32,
        access: u32,
        security: *const c_void,
        result: *mut usize,
        disposition: *mut u32,
    ) -> i32;
    fn RegSetValueExW(key: usize, name: *const u16, reserved: u32, kind: u32, data: *const u8, size: u32) -> i32;
    fn RegQueryValueExW(key: usize, name: *const u16, reserved: *mut u32, kind: *mut u32, data: *mut u8, size: *mut u32) -> i32;
    fn RegDeleteValueW(key: usize, name: *const u16) -> i32;
    fn RegCloseKey(key: usize) -> i32;
}

#[link(name = "shell32", kind = "raw-dylib")]
unsafe extern "system" {
    fn IsUserAnAdmin() -> i32;
    fn ShellExecuteW(
        hwnd: *mut c_void,
        operation: *const u16,
        file: *const u16,
        parameters: *const u16,
        directory: *const u16,
        show: i32,
    ) -> *mut c_void;
}

#[link(name = "user32", kind = "raw-dylib")]
unsafe extern "system" {
    fn MessageBoxW(hwnd: *mut c_void, text: *const u16, caption: *const u16, kind: u32) -> i32;
    fn FindWindowW(class: *const u16, title: *const u16) -> *mut c_void;
    fn FindWindowExW(
        parent: *mut c_void,
        after: *mut c_void,
        class: *const u16,
        title: *const u16,
    ) -> *mut c_void;
    fn ShowWindow(hwnd: *mut c_void, cmd: i32) -> i32;
    fn SetForegroundWindow(hwnd: *mut c_void) -> i32;
    fn SetWindowCompositionAttribute(hwnd: *mut c_void, data: *mut WindowCompositionAttributeData) -> i32;
}

#[link(name = "dwmapi", kind = "raw-dylib")]
unsafe extern "system" {
    fn DwmSetWindowAttribute(hwnd: *mut c_void, attribute: u32, value: *const c_void, size: u32) -> i32;
}

const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
const DWMWA_BORDER_COLOR: u32 = 34;
const DWMWCP_ROUND: u32 = 2;
const DWMWCP_DONOTROUND: u32 = 1;
const WCA_ACCENT_POLICY: u32 = 19;
const ACCENT_DISABLED: i32 = 0;
const ACCENT_ENABLE_TRANSPARENTGRADIENT: i32 = 2;
const ACCENT_ENABLE_ACRYLICBLURBEHIND: i32 = 4;

/// 给窗口启用深色 + Win11 圆角 + 去描边；`backdrop` 为真时额外开启系统亚克力材质。
pub fn prepare_window(hwnd: *mut c_void, backdrop: bool) -> bool {
    unsafe {
        let dark: u32 = 1;
        let corner: u32 = DWMWCP_ROUND;

        let dark_ok = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark as *const u32 as *const c_void,
            size_of::<u32>() as u32,
        );
        let corner_ok = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const u32 as *const c_void,
            size_of::<u32>() as u32,
        ) == 0;

        // 去掉系统窗口描边（否则无边框窗口四周会有一圈白线）
        let no_border: u32 = 0x0023_1E1C;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            &no_border as *const u32 as *const c_void,
            size_of::<u32>() as u32,
        );

        if !backdrop {
            return dark_ok == 0 && corner_ok;
        }

        // 主窗口自己画不透明底色，亚克力只是保险
        apply_accent(hwnd, 0xCC1C1E22)
    }
}

/// 毛玻璃弹窗：方角窗口，只保留模糊，暗度完全由分层窗口的 alpha 决定。
pub fn prepare_glass(hwnd: *mut c_void) -> bool {
    unsafe {
        let dark: u32 = 1;
        // 系统圆角会和分层窗口自己的 alpha 叠加，四角会出现明显色差，这里关掉
        let corner: u32 = DWMWCP_DONOTROUND;

        let dark_ok = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark as *const u32 as *const c_void,
            size_of::<u32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const u32 as *const c_void,
            size_of::<u32>() as u32,
        );

        let no_border: u32 = 0x0023_1E1C;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            &no_border as *const u32 as *const c_void,
            size_of::<u32>() as u32,
        );

        // 不要再加系统亚克力/背景材质：它会给窗口铺一层不透明底，
        // 导致分层窗口的 20% 不透明度完全透不出后面的内容。
        dark_ok == 0
    }
}

fn apply_accent(hwnd: *mut c_void, color: u32) -> bool {
    set_accent_policy(hwnd, ACCENT_ENABLE_ACRYLICBLURBEHIND, 2, color)
}

fn set_accent_policy(hwnd: *mut c_void, state: i32, flags: i32, gradient_color: u32) -> bool {
    unsafe {
        let mut accent = AccentPolicy {
            state,
            flags,
            gradient_color,
            animation_id: 0,
        };
        let mut data = WindowCompositionAttributeData {
            attribute: WCA_ACCENT_POLICY,
            data: &mut accent as *mut AccentPolicy as *mut c_void,
            size: size_of::<AccentPolicy>(),
        };

        SetWindowCompositionAttribute(hwnd, &mut data) != 0
    }
}

// ---------------------------------------------------------------- 任务栏外观

const TASKBAR_CLASS: &str = "Shell_TrayWnd";
const TASKBAR_SECONDARY_CLASS: &str = "Shell_SecondaryTrayWnd";

/// 枚举主任务栏与所有副显示器任务栏（副屏任务栏是各自的顶层窗口）。
pub fn taskbar_windows() -> Vec<usize> {
    unsafe {
        let mut windows = Vec::new();
        let primary = wide(TASKBAR_CLASS);
        let hwnd = FindWindowW(primary.as_ptr(), std::ptr::null());

        if !hwnd.is_null() {
            windows.push(hwnd as usize);
        }

        let secondary = wide(TASKBAR_SECONDARY_CLASS);
        let mut after: *mut c_void = std::ptr::null_mut();

        loop {
            let hwnd = FindWindowExW(std::ptr::null_mut(), after, secondary.as_ptr(), std::ptr::null());

            if hwnd.is_null() {
                break;
            }

            windows.push(hwnd as usize);
            after = hwnd;
        }

        windows
    }
}

/// 把所有任务栏背景设为与 TranslucentTB「透明」一致的效果；`false` 恢复系统默认外观。
pub fn set_taskbar_transparent(enabled: bool) -> bool {
    let (state, flags) = if enabled {
        (ACCENT_ENABLE_TRANSPARENTGRADIENT, 2)
    } else {
        (ACCENT_DISABLED, 0)
    };

    let mut applied = false;

    for hwnd in taskbar_windows() {
        applied |= set_accent_policy(hwnd as *mut c_void, state, flags, 0);
    }

    applied
}

/// 压缩当前进程堆：回收已无有效内容的堆页（对应 TranslucentTB 的「压缩 Thunk 堆」）。
/// 返回压缩后最大可用块大小，0 表示没有可回收内容或调用失败。
pub fn compact_heap() -> usize {
    unsafe { HeapCompact(GetProcessHeap(), 0) }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

// ---------------------------------------------------------------- 指标采集

#[derive(Clone, Copy, Default, Debug)]
pub struct Usage {
    pub total: u64,
    pub free: u64,
    pub used: u64,
    pub percent: f32,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct MemoryInfo {
    pub physical: Usage,
    pub page_file: Usage,
    pub system_cache: Usage,
}

fn ratio(used: u64, total: u64) -> f32 {
    if total == 0 { 0.0 } else { (used as f64 * 100.0 / total as f64) as f32 }
}

fn query(class: u32, buffer: &mut [u8]) -> i32 {
    let mut returned = 0u32;
    unsafe { NtQuerySystemInformation(class, buffer.as_mut_ptr() as *mut c_void, buffer.len() as u32, &mut returned) }
}

/// SystemBasicInformation 要求长度严格等于结构体大小，直接改用 GlobalMemoryStatusEx。
fn global_memory_status() -> (u64, u64) {
    let mut status = MemoryStatusEx {
        length: std::mem::size_of::<MemoryStatusEx>() as u32,
        ..Default::default()
    };

    if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
        return (0, 0);
    }

    (status.total_physical, status.available_physical)
}

fn system_page_size() -> u32 {
    let mut info = SystemInfo::default();
    unsafe { GetSystemInfo(&mut info) };

    if info.page_size == 0 { 4096 } else { info.page_size }
}

/// 三组内存指标，等价于 Mem Reduct 的主面板数据。
pub fn query_memory() -> MemoryInfo {
    let mut info = MemoryInfo::default();

    let mut perf_buf = [0u8; 4096];
    let mut cache_buf = [0u8; 512];
    let mut page_buf = [0u8; 8192];

    let page_size = system_page_size() as u64;
    let (total_physical, available_physical) = global_memory_status();

    let perf_ok = query(SYSTEM_PERFORMANCE_INFORMATION, &mut perf_buf) >= 0;
    let perf = unsafe { std::ptr::read_unaligned(perf_buf.as_ptr() as *const SystemPerformanceInformation) };

    info.physical.total = if total_physical > 0 { total_physical } else { available_physical };
    info.physical.free = if perf_ok {
        perf.available_pages as u64 * page_size
    } else {
        available_physical
    };
    info.physical.used = info.physical.total.saturating_sub(info.physical.free);
    info.physical.percent = ratio(info.physical.used, info.physical.total);

    if query(SYSTEM_FILECACHE_INFORMATION, &mut cache_buf) >= 0 {
        let cache = unsafe { std::ptr::read_unaligned(cache_buf.as_ptr() as *const SystemFileCacheInformation) };
        info.system_cache.total = cache.peak_size as u64;
        info.system_cache.used = cache.current_size as u64;
        info.system_cache.free = info.system_cache.total.saturating_sub(info.system_cache.used);
        info.system_cache.percent = ratio(info.system_cache.used, info.system_cache.total);
    }

    if query(SYSTEM_PAGEFILE_INFORMATION, &mut page_buf) >= 0 {
        let mut offset = 0usize;
        loop {
            if offset + std::mem::size_of::<SystemPageFileInformation>() > page_buf.len() {
                break;
            }

            let entry = unsafe { std::ptr::read_unaligned(page_buf.as_ptr().add(offset) as *const SystemPageFileInformation) };

            info.page_file.total += entry.total_size as u64 * page_size;
            info.page_file.used += entry.total_in_use as u64 * page_size;

            if entry.next_entry_offset == 0 {
                break;
            }

            offset += entry.next_entry_offset as usize;
        }

        info.page_file.free = info.page_file.total.saturating_sub(info.page_file.used);
        info.page_file.percent = ratio(info.page_file.used, info.page_file.total);
    }

    info
}

// ---------------------------------------------------------------- 清理

#[derive(Clone, Debug)]
pub struct CleanOutcome {
    /// (分区名称, NTSTATUS)
    pub results: Vec<(&'static str, i32)>,
    pub flushed_volumes: u32,
}

impl CleanOutcome {
    pub fn failures(&self) -> Vec<(&'static str, i32)> {
        self.results.iter().copied().filter(|(_, status)| *status < 0).collect()
    }
}

fn set_information(class: u32, data: *const c_void, length: u32) -> i32 {
    unsafe { NtSetSystemInformation(class, data, length) }
}

fn flush_volume_caches() -> u32 {
    let mut flushed = 0u32;
    let mut buffer = [0u16; 1024];

    let find = unsafe { FindFirstVolumeW(buffer.as_mut_ptr(), buffer.len() as u32) };

    if find.is_null() || find as isize == -1 {
        return 0;
    }

    loop {
        let name = buffer.iter().take_while(|c| **c != 0).copied().collect::<Vec<u16>>();

        if !name.is_empty() {
            let handle = unsafe {
                CreateFileW(
                    name.as_ptr(),
                    GENERIC_WRITE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    0,
                    null_mut(),
                )
            };

            if !handle.is_null() && handle as isize != -1 {
                unsafe {
                    FlushFileBuffers(handle);
                    CloseHandle(handle);
                }
                flushed += 1;
            }
        }

        if unsafe { FindNextVolumeW(find, buffer.as_mut_ptr(), buffer.len() as u32) } == 0 {
            break;
        }
    }

    unsafe { FindVolumeClose(find) };

    flushed
}

/// 采集诊断：返回各 NT 查询的原始状态码，用于排查采集失败。
pub fn diagnostics() -> String {
    let mut output = String::new();

    let (total_physical, available_physical) = global_memory_status();
    output.push_str(&format!(
        "GlobalMemoryStatusEx: total={} available={} page_size={}\r\n",
        total_physical,
        available_physical,
        system_page_size()
    ));

    let mut perf_buf = [0u8; 4096];
    let perf_status = query(SYSTEM_PERFORMANCE_INFORMATION, &mut perf_buf);
    let perf = unsafe { std::ptr::read_unaligned(perf_buf.as_ptr() as *const SystemPerformanceInformation) };
    output.push_str(&format!(
        "SystemPerformanceInformation: status={:#010x} available_pages={}\r\n",
        perf_status, perf.available_pages
    ));

    let mut cache_buf = [0u8; 512];
    let cache_status = query(SYSTEM_FILECACHE_INFORMATION, &mut cache_buf);
    let cache = unsafe { std::ptr::read_unaligned(cache_buf.as_ptr() as *const SystemFileCacheInformation) };
    output.push_str(&format!(
        "SystemFileCacheInformation: status={:#010x} current={} peak={}\r\n",
        cache_status, cache.current_size, cache.peak_size
    ));

    let mut page_buf = [0u8; 8192];
    let page_status = query(SYSTEM_PAGEFILE_INFORMATION, &mut page_buf);
    output.push_str(&format!(
        "SystemPageFileInformation: status={:#010x}\r\n",
        page_status
    ));

    let info = query_memory();
    output.push_str(&format!(
        "\r\n解析结果：物理 {}/{} ({:.0}%)，页面文件 {}/{} ({:.0}%)，缓存 {}/{} ({:.0}%)\r\n管理员={} 8.1+={} 10+={}",
        info.physical.used,
        info.physical.total,
        info.physical.percent,
        info.page_file.used,
        info.page_file.total,
        info.page_file.percent,
        info.system_cache.used,
        info.system_cache.total,
        info.system_cache.percent,
        is_elevated(),
        is_windows_8_1_or_later(),
        is_windows_10_or_later()
    ));

    output
}

/// 按掩码执行清理，返回每个分区的 NTSTATUS。
pub fn clean(mask: u8) -> CleanOutcome {
    clean_with_progress(mask, |_, _| {})
}

fn step_count(mask: u8) -> usize {
    let mut total = 0;

    for bit in [
        MASK_WORKINGSET,
        MASK_SYSTEM_FILE_CACHE,
        MASK_MODIFIED_LIST,
        MASK_STANDBY_LIST,
        MASK_STANDBY_PRIORITY0,
    ] {
        if mask & bit != 0 {
            total += 1;
        }
    }

    if mask & MASK_MODIFIED_FILE_CACHE != 0 {
        total += 1;
    }

    if mask & MASK_REGISTRY_CACHE != 0 && is_windows_8_1_or_later() {
        total += 1;
    }

    if mask & MASK_COMBINE_LISTS != 0 && is_windows_10_or_later() {
        total += 1;
    }

    total
}

/// 每完成一个分区回调一次 (已完成, 总数)，用于驱动进度显示。
pub fn clean_with_progress(mask: u8, mut on_step: impl FnMut(usize, usize)) -> CleanOutcome {
    let total = step_count(mask);
    let mut done = 0usize;
    let mut results = Vec::new();

    if mask & MASK_WORKINGSET != 0 {
        let command = MEMORY_EMPTY_WORKING_SETS;
        results.push((
            "工作集",
            set_information(SYSTEM_MEMORY_LIST_INFORMATION, &command as *const i32 as *const c_void, 4),
        ));

        done += 1;
        on_step(done, total);
    }

    if mask & MASK_SYSTEM_FILE_CACHE != 0 {
        let mut info = SystemFileCacheInformation::default();
        info.minimum_working_set = usize::MAX;
        info.maximum_working_set = usize::MAX;

        results.push((
            "系统文件缓存",
            set_information(
                SYSTEM_FILECACHE_INFORMATION_EX,
                &info as *const SystemFileCacheInformation as *const c_void,
                std::mem::size_of::<SystemFileCacheInformation>() as u32,
            ),
        ));

        done += 1;
        on_step(done, total);
    }

    let mut flushed_volumes = 0;

    if mask & MASK_MODIFIED_FILE_CACHE != 0 {
        flushed_volumes = flush_volume_caches();

        done += 1;
        on_step(done, total);
    }

    if mask & MASK_MODIFIED_LIST != 0 {
        let command = MEMORY_FLUSH_MODIFIED_LIST;
        results.push((
            "已修改页面列表",
            set_information(SYSTEM_MEMORY_LIST_INFORMATION, &command as *const i32 as *const c_void, 4),
        ));

        done += 1;
        on_step(done, total);
    }

    if mask & MASK_STANDBY_LIST != 0 {
        let command = MEMORY_PURGE_STANDBY_LIST;
        results.push((
            "待机列表",
            set_information(SYSTEM_MEMORY_LIST_INFORMATION, &command as *const i32 as *const c_void, 4),
        ));

        done += 1;
        on_step(done, total);
    }

    if mask & MASK_STANDBY_PRIORITY0 != 0 {
        let command = MEMORY_PURGE_LOW_PRIORITY_STANDBY_LIST;
        results.push((
            "待机列表（无优先级）",
            set_information(SYSTEM_MEMORY_LIST_INFORMATION, &command as *const i32 as *const c_void, 4),
        ));

        done += 1;
        on_step(done, total);
    }

    if mask & MASK_REGISTRY_CACHE != 0 && is_windows_8_1_or_later() {
        results.push((
            "注册表缓存",
            set_information(SYSTEM_REGISTRY_RECONCILIATION_INFORMATION, std::ptr::null(), 0),
        ));

        done += 1;
        on_step(done, total);
    }

    if mask & MASK_COMBINE_LISTS != 0 && is_windows_10_or_later() {
        let info = MemoryCombineInformationEx::default();
        results.push((
            "内存列表合并",
            set_information(
                SYSTEM_COMBINE_PHYSICAL_MEMORY_INFORMATION,
                &info as *const MemoryCombineInformationEx as *const c_void,
                std::mem::size_of::<MemoryCombineInformationEx>() as u32,
            ),
        ));

        done += 1;
        on_step(done, total);
    }

    CleanOutcome { results, flushed_volumes }
}

// ---------------------------------------------------------------- 系统信息

fn os_version() -> OsVersionInfo {
    let mut info = OsVersionInfo {
        size: std::mem::size_of::<OsVersionInfo>() as u32,
        major: 0,
        minor: 0,
        build: 0,
        platform_id: 0,
        csd_version: [0u16; 128],
    };

    unsafe { RtlGetVersion(&mut info) };

    info
}

pub fn is_windows_8_1_or_later() -> bool {
    let v = os_version();
    v.major > 6 || (v.major == 6 && v.minor >= 3)
}

pub fn is_windows_10_or_later() -> bool {
    os_version().major >= 10
}

pub fn windows_build() -> u32 {
    os_version().build
}

// ---------------------------------------------------------------- 提权

pub fn is_elevated() -> bool {
    unsafe {
        let mut token: *mut c_void = null_mut();

        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return IsUserAnAdmin() != 0;
        }

        let mut elevation = TokenElevation::default();
        let mut returned = 0u32;

        let ok = GetTokenInformation(
            token,
            TOKEN_ELEVATION_CLASS,
            &mut elevation as *mut TokenElevation as *mut c_void,
            std::mem::size_of::<TokenElevation>() as u32,
            &mut returned,
        ) != 0;

        CloseHandle(token);

        ok && elevation.token_is_elevated != 0
    }
}

fn enable_privilege(name: &str) -> bool {
    unsafe {
        let mut token: *mut c_void = null_mut();

        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        ) == 0
        {
            return false;
        }

        let name_w = wide(name);
        let mut luid = Luid::default();

        if LookupPrivilegeValueW(std::ptr::null(), name_w.as_ptr(), &mut luid) == 0 {
            CloseHandle(token);
            return false;
        }

        let privileges = TokenPrivileges {
            privilege_count: 1,
            luid,
            attributes: SE_PRIVILEGE_ENABLED,
        };

        let ok = AdjustTokenPrivileges(
            token,
            0,
            &privileges,
            0,
            null_mut(),
            null_mut(),
        ) != 0
            && GetLastError() != ERROR_NOT_ALL_ASSIGNED;

        CloseHandle(token);

        ok
    }
}

/// 清理系统缓存前必须持有的两个特权（与 C 版一致）。
pub fn enable_cleanup_privileges() -> bool {
    let profile = enable_privilege("SeProfileSingleProcessPrivilege");
    let quota = enable_privilege("SeIncreaseQuotaPrivilege");

    profile && quota
}

pub fn relaunch_elevated(arguments: &str) -> bool {
    let executable = std::env::current_exe().ok();

    let Some(executable) = executable else {
        return false;
    };

    let operation = wide("runas");
    let file = wide(&executable.to_string_lossy());
    let parameters = wide(arguments);

    let result = unsafe {
        ShellExecuteW(
            null_mut(),
            operation.as_ptr(),
            file.as_ptr(),
            parameters.as_ptr(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };

    result as isize > 32
}

// ---------------------------------------------------------------- 单实例

pub fn acquire_single_instance() -> bool {
    let name = wide("Local\\memreduct-rs-singleton");
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };

    if handle.is_null() {
        return true;
    }

    // 句柄故意不释放，进程退出时由系统回收。
    let _ = handle;

    unsafe { GetLastError() != ERROR_ALREADY_EXISTS }
}

pub fn activate_existing_window(title: &str) {
    let title_w = wide(title);
    let hwnd = unsafe { FindWindowW(std::ptr::null(), title_w.as_ptr()) };

    if !hwnd.is_null() {
        unsafe {
            ShowWindow(hwnd, SW_RESTORE);
            SetForegroundWindow(hwnd);
        }
    }
}

// ---------------------------------------------------------------- 自启动

/// 自启动使用「登录计划任务 + 最高权限」实现。
///
/// release 版带有 requireAdministrator 清单，而 Run 键注册的提权程序会在登录时
/// 被 UAC 静默拦截（不弹窗也不启动），所以改用计划任务，由任务计划程序直接以
/// 最高权限拉起进程。
const AUTORUN_TASK: &str = "Mem Reduct RS";
const AUTORUN_MARKER_KEY: &str = "Software\\Mem Reduct RS";
const AUTORUN_MARKER_VALUE: &str = "AutorunPath";
/// 旧版本写在 Run 键里的启动项，切换到计划任务后清理掉，避免重复启动。
const LEGACY_RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const LEGACY_RUN_VALUE: &str = "Mem Reduct RS";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 调用 `schtasks.exe`，返回是否成功（不弹控制台窗口）。
fn schtasks(arguments: &[&str]) -> bool {
    let executable = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("C:\\Windows"))
        .join("System32")
        .join("schtasks.exe");

    std::process::Command::new(executable)
        .args(arguments)
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn autorun_task_exists() -> bool {
    schtasks(&["/Query", "/TN", AUTORUN_TASK])
}

fn current_executable() -> Option<String> {
    std::env::current_exe()
        .ok()
        .map(|executable| executable.to_string_lossy().into_owned())
}

/// 计划任务本身不记录“给哪个路径创建的”，把路径写进独立注册表值用于比对，
/// 程序被移动后不会误报为已启用。
fn autorun_marker() -> Option<String> {
    unsafe {
        let mut key: usize = 0;
        let subkey = wide(AUTORUN_MARKER_KEY);

        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_QUERY_VALUE, &mut key) != 0 {
            return None;
        }

        let name = wide(AUTORUN_MARKER_VALUE);
        let mut kind = 0u32;
        let mut size = 0u32;
        let mut stored = None;

        if RegQueryValueExW(key, name.as_ptr(), null_mut(), &mut kind, null_mut(), &mut size) == 0 && size >= 2 {
            let mut data = vec![0u8; size as usize];

            if RegQueryValueExW(key, name.as_ptr(), null_mut(), &mut kind, data.as_mut_ptr(), &mut size) == 0 {
                let units: Vec<u16> = data
                    .chunks_exact(2)
                    .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                    .take_while(|unit| *unit != 0)
                    .collect();

                stored = Some(String::from_utf16_lossy(&units));
            }
        }

        RegCloseKey(key);

        stored
    }
}

fn set_autorun_marker(path: Option<&str>) -> bool {
    unsafe {
        let mut key: usize = 0;
        let subkey = wide(AUTORUN_MARKER_KEY);

        let created = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            std::ptr::null(),
            0,
            KEY_SET_VALUE,
            std::ptr::null(),
            &mut key,
            null_mut(),
        ) == 0;

        if !created {
            return false;
        }

        let name = wide(AUTORUN_MARKER_VALUE);
        let ok = match path {
            Some(path) => {
                let value: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();

                RegSetValueExW(
                    key,
                    name.as_ptr(),
                    0,
                    REG_SZ,
                    value.as_ptr() as *const u8,
                    (value.len() * std::mem::size_of::<u16>()) as u32,
                ) == 0
            }
            None => {
                RegDeleteValueW(key, name.as_ptr());

                true
            }
        };

        RegCloseKey(key);

        ok
    }
}

/// 删除旧版 Run 键启动项。
fn clear_legacy_autorun() {
    unsafe {
        let mut key: usize = 0;
        let subkey = wide(LEGACY_RUN_KEY);

        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_SET_VALUE, &mut key) != 0 {
            return;
        }

        let name = wide(LEGACY_RUN_VALUE);

        RegDeleteValueW(key, name.as_ptr());
        RegCloseKey(key);
    }
}

pub fn autorun_enabled() -> bool {
    let Some(executable) = current_executable() else {
        return false;
    };

    autorun_task_exists() && autorun_marker().as_deref() == Some(executable.as_str())
}

pub fn set_autorun(enabled: bool) -> bool {
    clear_legacy_autorun();

    let Some(executable) = current_executable() else {
        return false;
    };

    if enabled {
        let command = format!("\"{}\"", executable);
        let ok = schtasks(&[
            "/Create",
            "/F",
            "/TN",
            AUTORUN_TASK,
            "/SC",
            "ONLOGON",
            "/RL",
            "HIGHEST",
            // 交互式令牌：登录后在用户会话里启动，托盘图标才能显示
            "/IT",
            "/TR",
            &command,
        ]);

        if ok && set_autorun_marker(Some(&executable)) {
            return true;
        }

        // 失败时回滚，避免留下指向旧路径的任务
        set_autorun_marker(None);
        schtasks(&["/Delete", "/F", "/TN", AUTORUN_TASK]);

        false
    } else {
        set_autorun_marker(None);

        // 任务本就不存在时 Delete 会返回错误，按“已关闭”处理
        schtasks(&["/Delete", "/F", "/TN", AUTORUN_TASK]) || !autorun_task_exists()
    }
}

// ---------------------------------------------------------------- 消息框

pub fn message_box(text: &str, caption: &str, kind: u32) {
    let text_w = wide(text);
    let caption_w = wide(caption);

    unsafe {
        MessageBoxW(null_mut(), text_w.as_ptr(), caption_w.as_ptr(), kind | MB_TOPMOST);
    }
}

/// 本地时间，格式 `YYYY-MM-DD HH:MM`。
pub fn local_timestamp() -> String {
    let mut time = SystemTimeInfo::default();

    unsafe {
        GetLocalTime(&mut time);
    }

    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        time.year, time.month, time.day, time.hour, time.minute
    )
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];

    let mut value = bytes as f64;
    let mut unit = 0;

    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }

    if unit == 0 {
        format!("{} {}", bytes, UNITS[unit])
    } else {
        format!("{:.2} {}", value, UNITS[unit])
    }
}
