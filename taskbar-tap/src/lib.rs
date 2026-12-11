//! 注入 explorer.exe 的 TAP（Test Automation Provider）DLL。
//!
//! Win11 的任务栏由 XAML 绘制，外部进程无法通过 `SetWindowCompositionAttribute`
//! 改变它的背景，只能在同一进程内替换 XAML 画刷。工作流程：
//!
//! 1. 主程序把本 DLL 注入任务栏所在的 explorer.exe；
//! 2. `DllMain` 起线程调用 `InitializeXamlDiagnosticsEx`，与 XAML 诊断引擎建立会话；
//! 3. 引擎回调 `DllGetClassObject` 创建实现 `IObjectWithSite` 的对象，
//!    并通过 `SetSite` 把 `IXamlDiagnostics` 交给它；
//! 4. 订阅可视树变化，找到任务栏背景矩形（`BackgroundFill` / `BackgroundStroke`），
//!    记下原始画刷后把 `Fill` 换成透明画刷；
//! 5. 通过命名管道接收主程序的开关命令，再用 XAML 线程的 `CoreDispatcher`
//!    把改动投递到正确的线程上执行（XAML 对象有线程亲和性）。

#![allow(non_snake_case, non_camel_case_types)]

use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;

type HRESULT = i32;

const S_OK: HRESULT = 0;
const S_FALSE: HRESULT = 1;
const E_POINTER: HRESULT = 0x8000_4003u32 as i32;
const E_FAIL: HRESULT = 0x8000_4005u32 as i32;
const E_NOINTERFACE: HRESULT = 0x8000_4002u32 as i32;
const CLASS_E_CLASSNOTAVAILABLE: HRESULT = 0x8004_0111u32 as i32;

/// 主程序连接的管道名。
///
/// 带版本后缀：Explorer 里可能同时残留多个版本的注入模块，管道名相同会让
/// 旧模块抢走连接，命令就传不到新会话。改动注入逻辑时同步升级后缀。
const PIPE_NAME: &str = "\\\\.\\pipe\\MemReductRSTap4";

// ---------------------------------------------------------------- GUID

#[repr(C)]
#[derive(Clone, Copy)]
struct Guid {
    d1: u32,
    d2: u16,
    d3: u16,
    d4: [u8; 8],
}

const IID_IUNKNOWN: Guid = Guid { d1: 0, d2: 0, d3: 0, d4: [0xC0, 0, 0, 0, 0, 0, 0, 0x46] };
const IID_ICLASSFACTORY: Guid = Guid { d1: 1, d2: 0, d3: 0, d4: [0xC0, 0, 0, 0, 0, 0, 0, 0x46] };
const IID_IMARSHAL: Guid = Guid { d1: 0x69, d2: 0, d3: 0, d4: [0xC0, 0, 0, 0, 0, 0, 0, 0x46] };
const IID_IAGILEOBJECT: Guid = Guid { d1: 0x94, d2: 0, d3: 0, d4: [0xC0, 0, 0, 0, 0, 0, 0, 0x46] };
const IID_IOBJECTWITHSITE: Guid = Guid {
    d1: 0xFC48_01A3,
    d2: 0x2BA9,
    d3: 0x11CF,
    d4: [0xA2, 0x29, 0x00, 0xAA, 0x00, 0x3D, 0x73, 0x52],
};
/// IAgileReference
const IID_IAGILEREFERENCE: Guid = Guid {
    d1: 0x94EA_2B94,
    d2: 0xE9CC,
    d3: 0x49E0,
    d4: [0xC0, 0xFF, 0xEE, 0x64, 0xCA, 0x8F, 0x5B, 0x90],
};
/// IVisualTreeService3
const IID_VISUALTREESERVICE3: Guid = Guid {
    d1: 0x0E79_C6E0,
    d2: 0x85A0,
    d3: 0x4BE8,
    d4: [0xB4, 0x1A, 0x65, 0x5C, 0xF1, 0xFD, 0x19, 0xBD],
};
/// IVisualTreeServiceCallback
const IID_VISUALTREESERVICECALLBACK: Guid = Guid {
    d1: 0xAA7A_8931,
    d2: 0x80E4,
    d3: 0x4FEC,
    d4: [0x8F, 0x3B, 0x55, 0x3F, 0x87, 0xB4, 0x96, 0x6E],
};
/// IVisualTreeServiceCallback2
const IID_VISUALTREESERVICECALLBACK2: Guid = Guid {
    d1: 0xBAD9_EB88,
    d2: 0xAE77,
    d3: 0x4397,
    d4: [0xB9, 0x48, 0x5F, 0xA2, 0xDB, 0x0A, 0x19, 0xEA],
};
/// IXamlDiagnostics
const IID_IXAMLDIAGNOSTICS: Guid = Guid {
    d1: 0x18C9_E2B6,
    d2: 0x3F43,
    d3: 0x4116,
    d4: [0x9F, 0x2B, 0xFF, 0x93, 0x5D, 0x77, 0x70, 0xD2],
};
/// Windows.UI.Core.ICoreDispatcher
const IID_ICOREDISPATCHER: Guid = Guid {
    d1: 0x60DB_2FA8,
    d2: 0xB705,
    d3: 0x4FDE,
    d4: [0xA7, 0xD6, 0xEB, 0xBB, 0x18, 0x91, 0xD3, 0x9E],
};
/// Windows.UI.Core.DispatchedHandler
const IID_DISPATCHEDHANDLER: Guid = Guid {
    d1: 0xD1F2_76C4,
    d2: 0x98D8,
    d3: 0x4636,
    d4: [0xBF, 0x49, 0xEB, 0x79, 0x50, 0x75, 0x48, 0xE9],
};

/// 本 DLL 作为 TAP 的 CLSID，由 `InitializeXamlDiagnosticsEx` 原样传回。
const CLSID_TAP: Guid = Guid {
    d1: 0x8F3C_2A61,
    d2: 0x4E5B,
    d3: 0x4C7D,
    d4: [0x9A, 0x11, 0x2B, 0x6D, 0x44, 0x8E, 0x10, 0x01],
};

// ---------------------------------------------------------------- Win32

#[link(name = "kernel32", kind = "raw-dylib")]
unsafe extern "system" {
    fn CreateThread(
        attributes: *const c_void,
        stack: usize,
        start: unsafe extern "system" fn(*mut c_void) -> u32,
        param: *mut c_void,
        flags: u32,
        id: *mut u32,
    ) -> *mut c_void;
    fn GetModuleHandleExW(flags: u32, name: *const u16, module: *mut *mut c_void) -> i32;
    fn GetModuleFileNameW(module: *mut c_void, buffer: *mut u16, size: u32) -> u32;
    fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
    fn GetCurrentProcessId() -> u32;
    fn Sleep(milliseconds: u32);
    fn CreateNamedPipeW(
        name: *const u16,
        open_mode: u32,
        pipe_mode: u32,
        max_instances: u32,
        out_size: u32,
        in_size: u32,
        timeout: u32,
        security: *const c_void,
    ) -> *mut c_void;
    fn ConnectNamedPipe(pipe: *mut c_void, overlapped: *mut c_void) -> i32;
    fn DisconnectNamedPipe(pipe: *mut c_void) -> i32;
    fn FlushFileBuffers(handle: *mut c_void) -> i32;
    fn GetLastError() -> u32;
    fn ReadFile(handle: *mut c_void, buffer: *mut u8, size: u32, read: *mut u32, overlapped: *mut c_void) -> i32;
    fn WriteFile(handle: *mut c_void, buffer: *const u8, size: u32, written: *mut u32, overlapped: *mut c_void) -> i32;
    fn CloseHandle(handle: *mut c_void) -> i32;
}

#[link(name = "oleaut32", kind = "raw-dylib")]
unsafe extern "system" {
    fn SysAllocString(value: *const u16) -> *mut u16;
    fn SysFreeString(value: *mut u16);
}

#[link(name = "ole32", kind = "raw-dylib")]
unsafe extern "system" {
    fn CoInitializeEx(reserved: *const c_void, coinit: u32) -> HRESULT;
    fn CoTaskMemFree(memory: *mut c_void);
    fn CoCreateFreeThreadedMarshaler(outer: *mut c_void, marshaler: *mut *mut c_void) -> HRESULT;
}

const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: u32 = 0x0000_0004;
const GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT: u32 = 0x0000_0002;
const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
const PIPE_TYPE_BYTE: u32 = 0x0000_0000;
const PIPE_READMODE_BYTE: u32 = 0x0000_0000;
const PIPE_WAIT: u32 = 0x0000_0000;
const ERROR_PIPE_CONNECTED: u32 = 0x0000_0217;
/// 每次尝试后等会话就绪的步数与步长（100ms × 5 = 0.5 秒）。
const CONFIRM_STEPS: u32 = 5;
const CONFIRM_INTERVAL_MS: u32 = 100;
const RETRY_INTERVAL_MS: u32 = 400;
/// 本模块最多尝试几次。
///
/// 早期注入失败过的模块不会再成功，主程序会换一代新副本重试；
/// 这里只做短时间的兜底，避免留下一直在重试的僵尸线程。
const MAX_ATTEMPTS: u32 = 6;
/// 等 Explorer 自己加载 XAML 的轮询间隔。
const XAML_WAIT_MS: u32 = 200;
const COINIT_MULTITHREADED: u32 = 0;

/// 工作线程没有公寓时，跨公寓调用可能被卡住，这里显式进入 MTA。
fn init_com() {
    unsafe {
        let _ = CoInitializeEx(ptr::null(), COINIT_MULTITHREADED);
    }
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe fn guid_eq(pointer: *const Guid, expected: &Guid) -> bool {
    if pointer.is_null() {
        return false;
    }

    let value = &*pointer;

    value.d1 == expected.d1 && value.d2 == expected.d2 && value.d3 == expected.d3 && value.d4 == expected.d4
}

unsafe fn bstr_to_string(value: *const u16) -> String {
    if value.is_null() {
        return String::new();
    }

    // BSTR 指针前 4 字节保存字节长度
    let length = *((value as *const u32).sub(1)) as usize;

    if length == 0 || length > 8192 || length % 2 != 0 {
        return String::new();
    }

    String::from_utf16_lossy(std::slice::from_raw_parts(value, length / 2))
}

// ---------------------------------------------------------------- xamlom.h

#[repr(C)]
struct SourceInfo {
    file_name: *mut u16,
    line_number: u32,
    column_number: u32,
    char_position: u32,
    hash: *mut u16,
}

#[repr(C)]
struct ParentChildRelation {
    parent: u64,
    child: u64,
    child_index: u32,
}

#[repr(C)]
struct VisualElement {
    handle: u64,
    source: SourceInfo,
    type_name: *mut u16,
    name: *mut u16,
    num_children: u32,
}

#[repr(C)]
struct PropertyChainValue {
    index: u32,
    type_name: *mut u16,
    declaring_type: *mut u16,
    value_type: *mut u16,
    item_type: *mut u16,
    value: *mut u16,
    overridden: i32,
    metadata_bits: i64,
    property_name: *mut u16,
    chain_index: u32,
}

type AdviseVisualTreeChange = unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT;
type CreateInstance = unsafe extern "system" fn(*mut c_void, *const u16, *const u16, *mut u64) -> HRESULT;
type SetProperty = unsafe extern "system" fn(*mut c_void, u64, u64, u32) -> HRESULT;
type ClearProperty = unsafe extern "system" fn(*mut c_void, u64, u32) -> HRESULT;
type GetPropertyIndex = unsafe extern "system" fn(*mut c_void, u64, *const u16, *mut u32) -> HRESULT;
type GetProperty = unsafe extern "system" fn(*mut c_void, u64, u32, *mut u64) -> HRESULT;
type GetPropertyValuesChain =
    unsafe extern "system" fn(*mut c_void, u64, *mut u32, *mut *mut c_void, *mut u32, *mut *mut c_void) -> HRESULT;

/// IVisualTreeService3（只声明用到的槽位，前面用空指针占位保持偏移）。
#[repr(C)]
struct VisualTreeServiceVtbl {
    query_interface: *const c_void,
    add_ref: *const c_void,
    release: *const c_void,
    advise_visual_tree_change: AdviseVisualTreeChange,
    unadvise_visual_tree_change: *const c_void,
    get_enums: *const c_void,
    create_instance: CreateInstance,
    get_property_values_chain: GetPropertyValuesChain,
    set_property: SetProperty,
    clear_property: ClearProperty,
    get_collection_count: *const c_void,
    get_collection_elements: *const c_void,
    add_child: *const c_void,
    remove_child: *const c_void,
    clear_children: *const c_void,
    get_property_index: GetPropertyIndex,
    get_property: GetProperty,
}

type GetIInspectableFromHandle = unsafe extern "system" fn(*mut c_void, u64, *mut *mut c_void) -> HRESULT;
type RegisterInstance = unsafe extern "system" fn(*mut c_void, *mut c_void, *mut u64) -> HRESULT;

/// IXamlDiagnostics
#[repr(C)]
struct DiagnosticsVtbl {
    query_interface: *const c_void,
    add_ref: *const c_void,
    release: *const c_void,
    get_dispatcher: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
    get_ui_layer: *const c_void,
    get_application: *const c_void,
    get_iinspectable_from_handle: GetIInspectableFromHandle,
    get_handle_from_iinspectable: *const c_void,
    hit_test: *const c_void,
    register_instance: RegisterInstance,
    get_initialization_data: *const c_void,
}

/// ICoreDispatcher
#[repr(C)]
struct DispatcherVtbl {
    query_interface: *const c_void,
    add_ref: *const c_void,
    release: *const c_void,
    get_iids: *const c_void,
    get_runtime_class_name: *const c_void,
    get_trust_level: *const c_void,
    has_thread_access: unsafe extern "system" fn(*mut c_void, *mut u8) -> HRESULT,
    process_events: *const c_void,
    run_async: unsafe extern "system" fn(*mut c_void, i32, *mut c_void, *mut *mut c_void) -> HRESULT,
}

#[repr(C)]
struct IUnknownVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
}

// ---------------------------------------------------------------- 全局状态

static VTS3: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
static DIAG: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
static DISPATCHER: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());

/// 用户要求的状态：true 表示任务栏透明。
static ENABLED: AtomicBool = AtomicBool::new(false);
/// 诊断会话是否真的建立（引擎回调过 SetSite）。
///
/// `InitializeXamlDiagnosticsEx` 在 XAML 还没起来时会安静地返回 S_OK 却不做事，
/// 因此启动阶段不能只看返回值，要等这个标志。
static SESSION_READY: AtomicBool = AtomicBool::new(false);
/// 找到的 Fill 属性索引（所有 Rectangle 共用），0 表示尚未解析。
static FILL_INDEX: AtomicU32 = AtomicU32::new(0);
/// 透明画刷的实例句柄。
static TRANSPARENT_BRUSH: AtomicU64 = AtomicU64::new(0);

/// 任务栏背景矩形：元素句柄、Fill 属性索引、原始画刷对象。
static ENTRIES: Mutex<Vec<(u64, u32, usize)>> = Mutex::new(Vec::new());

// ---------------------------------------------------------------- 画刷替换

/// 解析 Fill 属性索引：优先走 GetPropertyIndex，失败时扫属性链。
unsafe fn resolve_fill_index(vts3: *mut c_void, element: u64) -> Option<u32> {
    let cached = FILL_INDEX.load(Ordering::Acquire);

    if cached != 0 {
        return Some(cached);
    }

    let vtbl = *(vts3 as *const *const VisualTreeServiceVtbl);
    let name = SysAllocString(wide("Fill").as_ptr());
    let mut index: u32 = 0;
    let mut found = ((*vtbl).get_property_index)(vts3, element, name, &mut index) >= 0 && index != 0;

    SysFreeString(name);

    if !found {
        let mut sources: u32 = 0;
        let mut source_ptr: *mut c_void = ptr::null_mut();
        let mut count: u32 = 0;
        let mut values: *mut c_void = ptr::null_mut();
        let hr = ((*vtbl).get_property_values_chain)(
            vts3,
            element,
            &mut sources,
            &mut source_ptr,
            &mut count,
            &mut values,
        );

        if hr >= 0 && !values.is_null() {
            let items = values as *mut PropertyChainValue;

            for position in 0..count as usize {
                let item = &*items.add(position);

                if bstr_to_string(item.property_name) == "Fill" {
                    index = item.index;
                    found = true;

                    break;
                }
            }
        }

        if !values.is_null() {
            CoTaskMemFree(values);
        }

        if !source_ptr.is_null() {
            CoTaskMemFree(source_ptr);
        }
    }

    if !found {
        return None;
    }

    FILL_INDEX.store(index, Ordering::Release);

    Some(index)
}

/// 取 Fill 当前的生效值句柄；本地没有值时从属性链里找。
unsafe fn current_fill(vts3: *mut c_void, element: u64, index: u32) -> u64 {
    let vtbl = *(vts3 as *const *const VisualTreeServiceVtbl);
    let mut value: u64 = 0;

    ((*vtbl).get_property)(vts3, element, index, &mut value);

    if value != 0 {
        return value;
    }

    let mut sources: u32 = 0;
    let mut source_ptr: *mut c_void = ptr::null_mut();
    let mut count: u32 = 0;
    let mut values: *mut c_void = ptr::null_mut();
    let hr = ((*vtbl).get_property_values_chain)(
        vts3,
        element,
        &mut sources,
        &mut source_ptr,
        &mut count,
        &mut values,
    );

    if hr >= 0 && !values.is_null() {
        let items = values as *mut PropertyChainValue;

        for position in 0..count as usize {
            let item = &*items.add(position);

            if bstr_to_string(item.property_name) != "Fill" {
                continue;
            }

            if let Ok(parsed) = bstr_to_string(item.value).parse::<u64>() {
                if parsed != 0 {
                    value = parsed;

                    break;
                }
            }
        }
    }

    if !values.is_null() {
        CoTaskMemFree(values);
    }

    if !source_ptr.is_null() {
        CoTaskMemFree(source_ptr);
    }

    value
}

/// 懒创建透明画刷（默认颜色即全透明）。
unsafe fn transparent_brush(vts3: *mut c_void) -> u64 {
    let cached = TRANSPARENT_BRUSH.load(Ordering::Acquire);

    if cached != 0 {
        return cached;
    }

    let vtbl = *(vts3 as *const *const VisualTreeServiceVtbl);
    let class = SysAllocString(wide("Windows.UI.Xaml.Media.SolidColorBrush").as_ptr());
    let mut brush: u64 = 0;
    let hr = ((*vtbl).create_instance)(vts3, class, ptr::null(), &mut brush);

    SysFreeString(class);

    if hr < 0 || brush == 0 {
        return 0;
    }

    TRANSPARENT_BRUSH.store(brush, Ordering::Release);

    brush
}

unsafe fn release_object(object: usize) {
    if object == 0 {
        return;
    }

    let vtbl = *(object as *const *const IUnknownVtbl);

    ((*vtbl).release)(object as *mut c_void);
}

/// 记录元素当前的原始画刷（保持引用，便于之后恢复）。
unsafe fn remember(vts3: *mut c_void, element: u64, index: u32, value: u64) {
    let brush = TRANSPARENT_BRUSH.load(Ordering::Acquire);

    if value == 0 || value == brush {
        return;
    }

    let diag = DIAG.load(Ordering::Acquire);

    if diag.is_null() {
        return;
    }

    let vtbl = *(diag as *const *const DiagnosticsVtbl);
    let mut object: *mut c_void = ptr::null_mut();

    if ((*vtbl).get_iinspectable_from_handle)(diag, value, &mut object) < 0 || object.is_null() {
        return;
    }

    if let Ok(mut entries) = ENTRIES.lock() {
        if let Some(position) = entries.iter().position(|entry| entry.0 == element) {
            release_object(entries[position].2);

            entries[position] = (element, index, object as usize);
        } else {
            entries.push((element, index, object as usize));
        }
    }
}

/// 把单个矩形的 Fill 换成透明画刷。
unsafe fn apply_element(element: u64) {
    let vts3 = VTS3.load(Ordering::Acquire);

    if vts3.is_null() {
        return;
    }

    let Some(index) = resolve_fill_index(vts3, element) else {
        return;
    };

    remember(vts3, element, index, current_fill(vts3, element, index));

    let brush = transparent_brush(vts3);

    if brush == 0 {
        return;
    }

    // 没有记录过原始画刷的元素，也要登记，便于开关与恢复
    if let Ok(mut entries) = ENTRIES.lock() {
        if !entries.iter().any(|entry| entry.0 == element) {
            entries.push((element, index, 0));
        }
    }

    let vtbl = *(vts3 as *const *const VisualTreeServiceVtbl);
    let mut hr = ((*vtbl).set_property)(vts3, element, brush, index);

    // 会话里缓存的画刷句柄可能随可视树重建失效，失败时重建一次
    if hr < 0 {
        TRANSPARENT_BRUSH.store(0, Ordering::Release);

        let retry = transparent_brush(vts3);

        if retry != 0 {
            hr = ((*vtbl).set_property)(vts3, element, retry, index);
        }
    }
}

/// 恢复所有已记录矩形的原始 Fill。
unsafe fn restore_all() {
    let vts3 = VTS3.load(Ordering::Acquire);

    if vts3.is_null() {
        return;
    }

    let diag = DIAG.load(Ordering::Acquire);
    let vtbl = *(vts3 as *const *const VisualTreeServiceVtbl);
    let snapshot = match ENTRIES.lock() {
        Ok(entries) => entries.clone(),
        Err(_) => return,
    };

    for (element, index, object) in snapshot {
        if object == 0 || diag.is_null() {
            ((*vtbl).clear_property)(vts3, element, index);

            continue;
        }

        let diag_vtbl = *(diag as *const *const DiagnosticsVtbl);
        let mut restored: u64 = 0;

        if ((*diag_vtbl).register_instance)(diag, object as *mut c_void, &mut restored) < 0 {
            continue;
        }

        ((*vtbl).set_property)(vts3, element, restored, index);
    }
}

unsafe fn apply_all() {
    let snapshot = match ENTRIES.lock() {
        Ok(entries) => entries.clone(),
        Err(_) => return,
    };

    for (element, _, _) in snapshot {
        apply_element(element);
    }
}

// ---------------------------------------------------------------- 投递器

#[repr(C)]
struct HandlerVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    invoke: unsafe extern "system" fn(*mut c_void) -> HRESULT,
}

#[repr(C)]
struct Handler {
    vtbl: *const HandlerVtbl,
    refs: AtomicU32,
    /// 1 = 应用透明，0 = 恢复默认
    action: u32,
    marshaler: *mut c_void,
    agile: AtomicPtr<c_void>,
}

#[repr(C)]
struct AgileRefVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    resolve: unsafe extern "system" fn(*mut c_void, *const Guid, *const Guid, *mut *mut c_void) -> HRESULT,
}

#[repr(C)]
struct AgileRef {
    vtbl: *const AgileRefVtbl,
    owner: *mut Handler,
}

static AGILE_VTBL: AgileRefVtbl = AgileRefVtbl {
    query_interface: agile_query_interface,
    add_ref: agile_add_ref,
    release: agile_release,
    resolve: agile_resolve,
};

static HANDLER_VTBL: HandlerVtbl = HandlerVtbl {
    query_interface: handler_query_interface,
    add_ref: handler_add_ref,
    release: handler_release,
    invoke: handler_invoke,
};

unsafe extern "system" fn handler_add_ref(this: *mut c_void) -> u32 {
    let handler = &*(this as *const Handler);

    handler.refs.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn handler_release(this: *mut c_void) -> u32 {
    let handler = &*(this as *const Handler);
    let remaining = handler.refs.fetch_sub(1, Ordering::Release) - 1;

    if remaining == 0 {
        drop(Box::from_raw(this as *mut Handler));
    }

    remaining
}

unsafe fn agile_for(handler: *mut Handler) -> *mut c_void {
    let existing = (*handler).agile.load(Ordering::Acquire);

    if !existing.is_null() {
        return existing;
    }

    let agile = Box::into_raw(Box::new(AgileRef { vtbl: &AGILE_VTBL, owner: handler })) as *mut c_void;

    (*handler).agile.store(agile, Ordering::Release);

    agile
}

unsafe extern "system" fn agile_query_interface(
    this: *mut c_void,
    riid: *const Guid,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() {
        return E_POINTER;
    }

    if guid_eq(riid, &IID_IUNKNOWN) || guid_eq(riid, &IID_IAGILEREFERENCE) {
        let owner = (*(this as *const AgileRef)).owner;

        handler_add_ref(owner as *mut c_void);
        *ppv = this;

        return S_OK;
    }

    *ppv = ptr::null_mut();

    E_NOINTERFACE
}

unsafe extern "system" fn agile_add_ref(this: *mut c_void) -> u32 {
    let owner = (*(this as *const AgileRef)).owner;

    handler_add_ref(owner as *mut c_void)
}

unsafe extern "system" fn agile_release(this: *mut c_void) -> u32 {
    let owner = (*(this as *const AgileRef)).owner;

    handler_release(owner as *mut c_void)
}

unsafe extern "system" fn agile_resolve(
    this: *mut c_void,
    _reference: *const Guid,
    riid: *const Guid,
    ppv: *mut *mut c_void,
) -> HRESULT {
    let owner = (*(this as *const AgileRef)).owner;

    handler_query_interface(owner as *mut c_void, riid, ppv)
}

unsafe extern "system" fn handler_query_interface(
    this: *mut c_void,
    riid: *const Guid,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() {
        return E_POINTER;
    }

    if guid_eq(riid, &IID_IUNKNOWN) || guid_eq(riid, &IID_DISPATCHEDHANDLER) || guid_eq(riid, &IID_IAGILEOBJECT) {
        handler_add_ref(this);
        *ppv = this;

        return S_OK;
    }

    if guid_eq(riid, &IID_IMARSHAL) {
        let marshaler = (*(this as *const Handler)).marshaler;

        if marshaler.is_null() {
            return E_NOINTERFACE;
        }

        let vtbl = *(marshaler as *const *const IUnknownVtbl);

        return ((*vtbl).query_interface)(marshaler, riid, ppv);
    }

    if guid_eq(riid, &IID_IAGILEREFERENCE) {
        let agile = agile_for(this as *mut Handler);
        let vtbl = *(agile as *const *const IUnknownVtbl);

        return ((*vtbl).query_interface)(agile, riid, ppv);
    }

    *ppv = ptr::null_mut();

    E_NOINTERFACE
}

unsafe extern "system" fn handler_invoke(this: *mut c_void) -> HRESULT {
    let handler = &*(this as *const Handler);

    if handler.action == 1 {
        apply_all();
    } else {
        restore_all();
    }

    S_OK
}

/// 把「应用」/「恢复」投递到 XAML 线程执行。
unsafe fn dispatch(action: u32) {
    let dispatcher = DISPATCHER.load(Ordering::Acquire);

    if dispatcher.is_null() {
        return;
    }

    let handler = Box::into_raw(Box::new(Handler {
        vtbl: &HANDLER_VTBL,
        refs: AtomicU32::new(1),
        action,
        marshaler: ptr::null_mut(),
        agile: AtomicPtr::new(ptr::null_mut()),
    }));
    let mut marshaler: *mut c_void = ptr::null_mut();

    if CoCreateFreeThreadedMarshaler(handler as *mut c_void, &mut marshaler) >= 0 {
        (*handler).marshaler = marshaler;
    }

    let vtbl = *(dispatcher as *const *const DispatcherVtbl);
    let mut async_action: *mut c_void = ptr::null_mut();
    // CoreDispatcherPriority::Normal = 0
    let hr = ((*vtbl).run_async)(dispatcher, 0, handler as *mut c_void, &mut async_action);

    if !async_action.is_null() {
        release_object(async_action as usize);
    }

    handler_release(handler as *mut c_void);

    if hr < 0 {
        // 投递失败时直接在当前线程尝试一次（失败也无副作用）
        handler_invoke_local(action);
    }
}

unsafe fn handler_invoke_local(action: u32) {
    if action == 1 {
        apply_all();
    } else {
        restore_all();
    }
}

// ---------------------------------------------------------------- 管道

/// 命名管道服务：接收主程序的开关命令。
unsafe extern "system" fn pipe_thread(_param: *mut c_void) -> u32 {
    init_com();

    let name = wide(PIPE_NAME);

    loop {
        let pipe = CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            1,
            64,
            64,
            0,
            ptr::null(),
        );

        if pipe.is_null() || pipe as isize == -1 {
            // 同名实例暂时被占用（同版本的旧模块），稍后重试，不要直接退出
            Sleep(1000);

            continue;
        }

        // 客户端可能在 ConnectNamedPipe 之前就已经连上，此时函数返回 0 并给出
        // ERROR_PIPE_CONNECTED，这种情况同样算连接成功。
        let connected =
            ConnectNamedPipe(pipe, ptr::null_mut()) != 0 || GetLastError() == ERROR_PIPE_CONNECTED;

        if connected {
            let mut command: u8 = 0;
            let mut read: u32 = 0;

            if ReadFile(pipe, &mut command, 1, &mut read, ptr::null_mut()) != 0 && read == 1 {
                let enable = command == b'1';

                ENABLED.store(enable, Ordering::Release);

                // 先回应再投递：投递要等引擎线程执行，主程序无需等待。
                let mut written: u32 = 0;
                let answer: u8 = b'K';

                WriteFile(pipe, &answer, 1, &mut written, ptr::null_mut());
                // 阻塞到客户端读走应答，否则紧接着的断开会把缓冲区里的字节丢弃
                FlushFileBuffers(pipe);

                dispatch(u32::from(enable));
            }
        }

        DisconnectNamedPipe(pipe);
        CloseHandle(pipe);
    }
}

// ---------------------------------------------------------------- 可视树订阅

#[repr(C)]
struct WatcherVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    on_visual_tree_change:
        unsafe extern "system" fn(*mut c_void, *const ParentChildRelation, *const VisualElement, i32) -> HRESULT,
    on_element_state_changed: unsafe extern "system" fn(*mut c_void, u64, i32, *const u16) -> HRESULT,
}

#[repr(C)]
struct Watcher {
    vtbl: *const WatcherVtbl,
    refs: AtomicU32,
}

static WATCHER_VTBL: WatcherVtbl = WatcherVtbl {
    query_interface: watcher_query_interface,
    add_ref: watcher_add_ref,
    release: watcher_release,
    on_visual_tree_change: watcher_on_visual_tree_change,
    on_element_state_changed: watcher_on_element_state_changed,
};

unsafe extern "system" fn watcher_query_interface(
    this: *mut c_void,
    riid: *const Guid,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() {
        return E_POINTER;
    }

    if guid_eq(riid, &IID_IUNKNOWN)
        || guid_eq(riid, &IID_VISUALTREESERVICECALLBACK)
        || guid_eq(riid, &IID_VISUALTREESERVICECALLBACK2)
    {
        watcher_add_ref(this);
        *ppv = this;

        return S_OK;
    }

    *ppv = ptr::null_mut();

    E_NOINTERFACE
}

unsafe extern "system" fn watcher_add_ref(this: *mut c_void) -> u32 {
    let watcher = &*(this as *const Watcher);

    watcher.refs.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn watcher_release(this: *mut c_void) -> u32 {
    let watcher = &*(this as *const Watcher);
    let remaining = watcher.refs.fetch_sub(1, Ordering::Release) - 1;

    if remaining == 0 {
        drop(Box::from_raw(this as *mut Watcher));
    }

    remaining
}

unsafe extern "system" fn watcher_on_visual_tree_change(
    _this: *mut c_void,
    _relation: *const ParentChildRelation,
    element: *const VisualElement,
    mutation: i32,
) -> HRESULT {
    if element.is_null() {
        return S_OK;
    }

    let element = &*element;
    let type_name = bstr_to_string(element.type_name);
    let name = bstr_to_string(element.name);
    let handle = element.handle;

    // 引擎把字符串所有权交给回调，解析后释放
    SysFreeString(element.type_name);
    SysFreeString(element.name);
    SysFreeString(element.source.file_name);
    SysFreeString(element.source.hash);

    // 0 = Add，1 = Remove
    if mutation != 0 {
        if name == "BackgroundFill" || name == "BackgroundStroke" {
            if let Ok(mut entries) = ENTRIES.lock() {
                if let Some(position) = entries.iter().position(|entry| entry.0 == handle) {
                    release_object(entries[position].2);

                    entries.remove(position);
                }
            }
        }

        return S_OK;
    }

    if type_name != "Windows.UI.Xaml.Shapes.Rectangle" || (name != "BackgroundFill" && name != "BackgroundStroke") {
        return S_OK;
    }

    if ENABLED.load(Ordering::Acquire) {
        apply_element(handle);
    } else {
        // 关闭状态下先记住元素，等主程序打开开关时可以直接应用
        let vts3 = VTS3.load(Ordering::Acquire);

        if !vts3.is_null() {
            if let Some(index) = resolve_fill_index(vts3, handle) {
                remember(vts3, handle, index, current_fill(vts3, handle, index));

                if let Ok(mut entries) = ENTRIES.lock() {
                    if !entries.iter().any(|entry| entry.0 == handle) {
                        entries.push((handle, index, 0));
                    }
                }
            }
        }
    }

    S_OK
}

unsafe extern "system" fn watcher_on_element_state_changed(
    _this: *mut c_void,
    _element: u64,
    _state: i32,
    _context: *const u16,
) -> HRESULT {
    S_OK
}

struct AdviseArgs {
    vts3: *mut c_void,
    watcher: *mut c_void,
}

unsafe extern "system" fn advise_thread(param: *mut c_void) -> u32 {
    let args = Box::from_raw(param as *mut AdviseArgs);

    init_com();

    let vtbl = *(args.vts3 as *const *const VisualTreeServiceVtbl);

    ((*vtbl).advise_visual_tree_change)(args.vts3, args.watcher);

    0
}

// ---------------------------------------------------------------- TAP 对象

#[repr(C)]
struct ObjectWithSiteVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    set_site: unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT,
    get_site: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> HRESULT,
}

#[repr(C)]
struct Tap {
    vtbl: *const ObjectWithSiteVtbl,
    refs: AtomicU32,
    site: AtomicPtr<c_void>,
}

static TAP_VTBL: ObjectWithSiteVtbl = ObjectWithSiteVtbl {
    query_interface: tap_query_interface,
    add_ref: tap_add_ref,
    release: tap_release,
    set_site: tap_set_site,
    get_site: tap_get_site,
};

unsafe extern "system" fn tap_query_interface(
    this: *mut c_void,
    riid: *const Guid,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() {
        return E_POINTER;
    }

    if guid_eq(riid, &IID_IUNKNOWN) || guid_eq(riid, &IID_IOBJECTWITHSITE) {
        tap_add_ref(this);
        *ppv = this;

        return S_OK;
    }

    *ppv = ptr::null_mut();

    E_NOINTERFACE
}

unsafe extern "system" fn tap_add_ref(this: *mut c_void) -> u32 {
    let tap = &*(this as *const Tap);

    tap.refs.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn tap_release(this: *mut c_void) -> u32 {
    let tap = &*(this as *const Tap);
    let remaining = tap.refs.fetch_sub(1, Ordering::Release) - 1;

    if remaining == 0 {
        drop(Box::from_raw(this as *mut Tap));
    }

    remaining
}

unsafe extern "system" fn tap_set_site(this: *mut c_void, site: *mut c_void) -> HRESULT {
    let tap = &*(this as *const Tap);

    tap.site.store(site, Ordering::Release);

    if site.is_null() {
        return S_OK;
    }

    // 多次重试可能换来多个迟到的回调，只接受第一个真正可用的会话
    if !VTS3.load(Ordering::Acquire).is_null() {
        return S_OK;
    }

    let unknown = *(site as *const *const IUnknownVtbl);
    let mut vts3: *mut c_void = ptr::null_mut();

    if ((*unknown).query_interface)(site, &IID_VISUALTREESERVICE3, &mut vts3) < 0 || vts3.is_null() {
        return E_FAIL;
    }

    VTS3.store(vts3, Ordering::Release);
    SESSION_READY.store(true, Ordering::Release);

    // 诊断接口：用于把句柄还原成对象、重新注册对象
    let mut diag: *mut c_void = ptr::null_mut();

    if ((*unknown).query_interface)(site, &IID_IXAMLDIAGNOSTICS, &mut diag) >= 0 && !diag.is_null() {
        DIAG.store(diag, Ordering::Release);
    }

    // XAML 线程的调度器：属性修改必须回到该线程执行
    let mut dispatcher_object: *mut c_void = ptr::null_mut();

    if !diag.is_null() {
        let diag_vtbl = *(diag as *const *const DiagnosticsVtbl);

        if ((*diag_vtbl).get_dispatcher)(diag, &mut dispatcher_object) >= 0 && !dispatcher_object.is_null() {
            let dispatcher_unknown = *(dispatcher_object as *const *const IUnknownVtbl);
            let mut dispatcher: *mut c_void = ptr::null_mut();

            if ((*dispatcher_unknown).query_interface)(dispatcher_object, &IID_ICOREDISPATCHER, &mut dispatcher) >= 0
                && !dispatcher.is_null()
            {
                DISPATCHER.store(dispatcher, Ordering::Release);
            }
        }
    }

    let watcher = Box::into_raw(Box::new(Watcher {
        vtbl: &WATCHER_VTBL,
        refs: AtomicU32::new(1),
    })) as *mut c_void;
    let args = Box::into_raw(Box::new(AdviseArgs { vts3, watcher }));

    CreateThread(ptr::null(), 0, advise_thread, args as *mut c_void, 0, ptr::null_mut());
    CreateThread(ptr::null(), 0, pipe_thread, ptr::null_mut(), 0, ptr::null_mut());

    S_OK
}

unsafe extern "system" fn tap_get_site(this: *mut c_void, _riid: *const Guid, ppv: *mut *mut c_void) -> HRESULT {
    if ppv.is_null() {
        return E_POINTER;
    }

    *ppv = (*(this as *const Tap)).site.load(Ordering::Acquire);

    if (*ppv).is_null() {
        return E_NOINTERFACE;
    }

    S_OK
}

// ---------------------------------------------------------------- 类工厂

#[repr(C)]
struct ClassFactoryVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    create_instance: unsafe extern "system" fn(*mut c_void, *mut c_void, *const Guid, *mut *mut c_void) -> HRESULT,
    lock_server: unsafe extern "system" fn(*mut c_void, i32) -> HRESULT,
}

#[repr(C)]
struct Factory {
    vtbl: *const ClassFactoryVtbl,
}

unsafe impl Sync for Factory {}

static FACTORY_VTBL: ClassFactoryVtbl = ClassFactoryVtbl {
    query_interface: factory_query_interface,
    add_ref: factory_add_ref,
    release: factory_release,
    create_instance: factory_create_instance,
    lock_server: factory_lock_server,
};

static FACTORY: Factory = Factory { vtbl: &FACTORY_VTBL };
static FACTORY_REFS: AtomicU32 = AtomicU32::new(1);

unsafe extern "system" fn factory_query_interface(
    _this: *mut c_void,
    riid: *const Guid,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() {
        return E_POINTER;
    }

    if guid_eq(riid, &IID_IUNKNOWN) || guid_eq(riid, &IID_ICLASSFACTORY) {
        FACTORY_REFS.fetch_add(1, Ordering::Relaxed);
        *ppv = &FACTORY as *const Factory as *mut c_void;

        return S_OK;
    }

    *ppv = ptr::null_mut();

    E_NOINTERFACE
}

unsafe extern "system" fn factory_add_ref(_this: *mut c_void) -> u32 {
    FACTORY_REFS.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn factory_release(_this: *mut c_void) -> u32 {
    FACTORY_REFS.fetch_sub(1, Ordering::Relaxed) - 1
}

unsafe extern "system" fn factory_create_instance(
    _this: *mut c_void,
    outer: *mut c_void,
    riid: *const Guid,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() {
        return E_POINTER;
    }

    if !outer.is_null() {
        return E_NOINTERFACE;
    }

    let tap = Box::into_raw(Box::new(Tap {
        vtbl: &TAP_VTBL,
        refs: AtomicU32::new(1),
        site: AtomicPtr::new(ptr::null_mut()),
    })) as *mut c_void;

    if guid_eq(riid, &IID_IUNKNOWN) || guid_eq(riid, &IID_IOBJECTWITHSITE) {
        *ppv = tap;

        S_OK
    } else {
        drop(Box::from_raw(tap as *mut Tap));
        *ppv = ptr::null_mut();

        E_NOINTERFACE
    }
}

unsafe extern "system" fn factory_lock_server(_this: *mut c_void, _lock: i32) -> HRESULT {
    S_OK
}

// ---------------------------------------------------------------- 注入入口

type InitializeXamlDiagnosticsEx =
    unsafe extern "system" fn(*const u16, u32, *const u16, *const u16, *const Guid, *const u16) -> HRESULT;

fn self_path() -> Option<String> {
    unsafe {
        let mut module: *mut c_void = ptr::null_mut();
        let address = bootstrap as *const () as *const u16;

        if GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            address,
            &mut module,
        ) == 0
        {
            return None;
        }

        let mut buffer = [0u16; 1024];
        let length = GetModuleFileNameW(module, buffer.as_mut_ptr(), buffer.len() as u32);

        if length == 0 {
            return None;
        }

        Some(String::from_utf16_lossy(&buffer[..length as usize]))
    }
}

/// 与 XAML 诊断引擎建立会话。
///
/// 引擎在 XAML 还没就绪时会安静地返回 S_OK 却不真正建立会话，所以每次调用之后都要
/// 等 `SetSite` 回调把会话标记为可用，没等到就换个端点名再试。这里不设次数上限：
/// 程序随登录自启动时可能远早于任务栏初始化，必须一直等到建好会话为止。
unsafe extern "system" fn bootstrap(_param: *mut c_void) -> u32 {
    init_com();

    let pid = GetCurrentProcessId();
    let Some(dll) = self_path() else {
        return 1;
    };

    // XAML 必须由 Explorer 自己加载：这里若主动 LoadLibrary，会把 XAML 提前初始化，
    // 诊断引擎之后再也接不上真正的 XAML 核心（登录早期注入时表现为永远没有会话）。
    let xaml_name = wide("Windows.UI.Xaml.dll");
    let xaml = loop {
        let module = GetModuleHandleW(xaml_name.as_ptr());

        if !module.is_null() {
            break module;
        }

        Sleep(XAML_WAIT_MS);
    };

    let address = GetProcAddress(xaml, c"InitializeXamlDiagnosticsEx".to_bytes_with_nul().as_ptr());

    if address.is_null() {
        return 3;
    }

    let initialize: InitializeXamlDiagnosticsEx = std::mem::transmute(address);
    let dll_wide = wide(&dll);
    let mut attempts: u32 = 1;

    loop {
        let endpoint = wide(&format!("VisualDiagConnection{attempts}"));
        let path = dll_wide.clone();

        // 同一线程重复调用会直接返回 S_OK 而不再初始化，因此每次重试换一个线程
        let _ = std::thread::Builder::new()
            .name(format!("tap-{attempts}"))
            .spawn(move || unsafe {
                init_com();

                initialize(endpoint.as_ptr(), pid, ptr::null(), path.as_ptr(), &CLSID_TAP, ptr::null())
            })
            .map(|handle| handle.join());

        // 真正的成功标志是引擎回调了 SetSite
        for _ in 0..CONFIRM_STEPS {
            if SESSION_READY.load(Ordering::Acquire) {
                return 0;
            }

            Sleep(CONFIRM_INTERVAL_MS);
        }

        if attempts >= MAX_ATTEMPTS {
            return 4;
        }

        attempts = attempts.saturating_add(1);

        Sleep(RETRY_INTERVAL_MS);
    }
}

#[no_mangle]
pub extern "system" fn DllMain(_instance: *mut c_void, reason: u32, _reserved: *mut c_void) -> i32 {
    const DLL_PROCESS_ATTACH: u32 = 1;

    if reason == DLL_PROCESS_ATTACH {
        unsafe {
            CreateThread(ptr::null(), 0, bootstrap, ptr::null_mut(), 0, ptr::null_mut());
        }
    }

    1
}

#[no_mangle]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    S_FALSE
}

#[no_mangle]
pub extern "system" fn DllGetClassObject(rclsid: *const Guid, riid: *const Guid, ppv: *mut *mut c_void) -> HRESULT {
    if ppv.is_null() {
        return E_POINTER;
    }

    unsafe {
        if !guid_eq(rclsid, &CLSID_TAP) {
            return CLASS_E_CLASSNOTAVAILABLE;
        }

        factory_query_interface(ptr::null_mut(), riid, ppv)
    }
}
