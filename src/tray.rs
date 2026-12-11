//! 托盘图标：GDI 绘制圆球数字图标（Shell_NotifyIconW）+ 原生右键菜单。

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use crate::config::Config;
use crate::sys;
use crate::win::*;

const WM_NULL: u32 = 0;

const ID_TOGGLE: usize = 1;
const ID_CLEAN: usize = 2;
const ID_AUTO: usize = 3;
const ID_INTERVAL: usize = 4;
const ID_AUTORUN: usize = 5;
const ID_SETTINGS: usize = 6;
const ID_EXIT: usize = 7;
const ID_REGION_BASE: usize = 100;

pub enum Action {
    ToggleWindow,
    Clean,
    Settings,
    Exit,
    ToggleAuto,
    ToggleInterval,
    ToggleAutorun,
    ToggleRegion(u8),
}

/// 托盘刷新句柄：UI 只投递最新状态，真正的 Shell 调用在后台线程执行，
/// 避免 Explorer 繁忙或被清理操作拖住时阻塞窗口消息循环。
pub struct TrayHandle {
    state: Arc<(Mutex<Option<(i32, String)>>, Condvar)>,
    stop: Arc<AtomicBool>,
}

impl TrayHandle {
    pub fn spawn(hwnd: HWND, tooltip: &str) -> Option<Self> {
        let state = Arc::new((Mutex::new(None), Condvar::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let worker_state = state.clone();
        let worker_stop = stop.clone();
        let hwnd = hwnd as usize;
        let initial = tooltip.to_string();

        std::thread::Builder::new()
            .name("tray".into())
            .spawn(move || worker(hwnd as HWND, initial, worker_state, worker_stop))
            .ok()?;

        Some(Self { state, stop })
    }

    /// 只覆盖“最新状态”，不排队，Explorer 卡住时也不会堆积。
    pub fn update(&self, percent: i32, tooltip: &str) {
        let (lock, cvar) = &*self.state;

        if let Ok(mut slot) = lock.lock() {
            *slot = Some((percent, tooltip.to_string()));
        }

        cvar.notify_one();
    }

    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Release);
        self.state.1.notify_all();
    }
}

fn worker(hwnd: HWND, initial: String, state: Arc<(Mutex<Option<(i32, String)>>, Condvar)>, stop: Arc<AtomicBool>) {
    let Some(mut tray) = Tray::new(hwnd, &initial) else {
        return;
    };

    let (lock, cvar) = &*state;

    loop {
        let mut slot = lock.lock().unwrap_or_else(|error| error.into_inner());

        loop {
            if stop.load(Ordering::Acquire) {
                drop(slot);
                tray.remove();

                return;
            }

            if let Some((percent, tooltip)) = slot.take() {
                drop(slot);
                tray.update(percent, &tooltip);
                slot = lock.lock().unwrap_or_else(|error| error.into_inner());

                continue;
            }

            slot = match cvar.wait_timeout(slot, Duration::from_millis(500)) {
                Ok((guard, _)) => guard,
                Err(error) => error.into_inner().0,
            };
        }
    }
}

pub struct Tray {
    hwnd: HWND,
    icon: HICON,
    last_percent: i32,
    added: bool,
}

impl Tray {
    pub fn new(hwnd: HWND, tooltip: &str) -> Option<Self> {
        let icon = create_icon(0);

        if icon.is_null() {
            return None;
        }

        let mut tray = Self {
            hwnd,
            icon,
            last_percent: 0,
            added: false,
        };

        tray.added = tray.add(tooltip);

        if !tray.added {
            unsafe {
                DestroyIcon(icon);
            }

            return None;
        }

        let mut data = tray.data();
        data.version = 4;
        unsafe {
            Shell_NotifyIconW(NIM_SETVERSION, &data);
        }

        Some(tray)
    }

    fn data(&self) -> NotifyIconDataW {
        let mut data = NotifyIconDataW::default();

        data.size = std::mem::size_of::<NotifyIconDataW>() as u32;
        data.hwnd = self.hwnd;
        data.id = 1;
        data.flags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        data.callback_message = crate::ui::WM_TRAY;
        data.icon = self.icon;

        data
    }

    fn add(&self, tooltip: &str) -> bool {
        let mut data = self.data();

        put_tip(&mut data.tip, tooltip);

        unsafe { Shell_NotifyIconW(NIM_ADD, &data) != 0 }
    }

    /// 更新数字图标与提示文字。
    pub fn update(&mut self, percent: i32, tooltip: &str) {
        if !self.added {
            return;
        }

        let percent = percent.clamp(0, 100);
        let mut data = self.data();
        let mut fresh: HICON = std::ptr::null_mut();

        if percent != self.last_percent {
            let icon = create_icon(percent);

            if !icon.is_null() {
                fresh = icon;
                data.icon = icon;
            }
        }

        put_tip(&mut data.tip, tooltip);

        let ok = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) } != 0;

        if !fresh.is_null() {
            if ok {
                let stale = self.icon;

                self.icon = fresh;
                self.last_percent = percent;

                // 系统切换到新图标后才能释放旧图标，否则托盘会短暂显示空图标
                if !stale.is_null() {
                    unsafe {
                        DestroyIcon(stale);
                    }
                }
            } else {
                // 更新失败时保留旧图标，避免泄漏也不会出现空白
                unsafe {
                    DestroyIcon(fresh);
                }
            }
        }
    }

    pub fn remove(&mut self) {
        if self.added {
            let data = self.data();

            unsafe {
                Shell_NotifyIconW(NIM_DELETE, &data);
            }

            self.added = false;
        }

        if !self.icon.is_null() {
            unsafe {
                DestroyIcon(self.icon);
            }

            self.icon = std::ptr::null_mut();
        }
    }

    /// 构建右键菜单（不弹窗，不派发消息）。失败时返回空句柄。
    pub fn build_menu(config: &Config, autorun: bool) -> HMENU {
        unsafe {
            let menu = CreatePopupMenu();

            if menu.is_null() {
                return menu;
            }

            let regions = CreatePopupMenu();
            let mask = config.reduct_mask();

            if !regions.is_null() {
                for (index, (bit, label)) in sys::REGIONS.iter().enumerate() {
                    let flags = MF_STRING | if mask & bit != 0 { MF_CHECKED } else { 0 };

                    let text = wide(label);

                    AppendMenuW(regions, flags, ID_REGION_BASE + index, text.as_ptr());
                }
            }

            let auto = config.get_bool("AutoreductEnable", false);
            let interval = config.get_bool("AutoreductIntervalEnable", false);

            append(menu, MF_STRING, ID_TOGGLE, "显示 / 隐藏");
            append(menu, MF_STRING, ID_CLEAN, "立即清理");
            append(menu, MF_SEPARATOR, 0, "");
            append(
                menu,
                MF_STRING | if auto { MF_CHECKED } else { 0 },
                ID_AUTO,
                "超阈值时自动清理",
            );
            append(
                menu,
                MF_STRING | if interval { MF_CHECKED } else { 0 },
                ID_INTERVAL,
                "按周期自动清理",
            );

            let regions_text = wide("清理区域");

            AppendMenuW(menu, MF_POPUP, regions as usize, regions_text.as_ptr());

            append(menu, MF_SEPARATOR, 0, "");
            append(
                menu,
                MF_STRING | if autorun { MF_CHECKED } else { 0 },
                ID_AUTORUN,
                "开机自启",
            );
            append(menu, MF_STRING, ID_SETTINGS, "设置…");
            append(menu, MF_STRING, ID_EXIT, "退出");

            menu
        }
    }

    /// 弹出菜单并返回选中的动作。必须在调用方不持有 `App` 借用时执行。
    pub fn track_menu(hwnd: HWND, menu: HMENU) -> Option<Action> {
        unsafe {
            let mut point = Point::default();

            GetCursorPos(&mut point);
            SetForegroundWindow(hwnd);

            let command = TrackPopupMenu(
                menu,
                TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
                point.x,
                point.y,
                0,
                hwnd,
                std::ptr::null(),
            );

            DestroyMenu(menu);
            PostMessageW(hwnd, WM_NULL, 0, 0);

            match command as usize {
                ID_TOGGLE => Some(Action::ToggleWindow),
                ID_CLEAN => Some(Action::Clean),
                ID_SETTINGS => Some(Action::Settings),
                ID_EXIT => Some(Action::Exit),
                ID_AUTO => Some(Action::ToggleAuto),
                ID_INTERVAL => Some(Action::ToggleInterval),
                ID_AUTORUN => Some(Action::ToggleAutorun),
                value if value >= ID_REGION_BASE => sys::REGIONS
                    .get(value - ID_REGION_BASE)
                    .map(|(bit, _)| Action::ToggleRegion(*bit)),
                _ => None,
            }
        }
    }
}

fn append(menu: HMENU, flags: u32, id: usize, text: &str) {
    let text = wide(text);

    unsafe {
        AppendMenuW(menu, flags, id, text.as_ptr());
    }
}

fn put_tip(target: &mut [u16; 128], text: &str) {
    let text: Vec<u16> = text.encode_utf16().take(127).collect();

    for (index, unit) in text.iter().enumerate() {
        target[index] = *unit;
    }

    target[text.len()] = 0;
}

// ---------------------------------------------------------------- 图标绘制

/// 圆球图标：底色随物理内存占用变化，数字用系统字体绘制。
fn paint_icon(percent: i32) -> Vec<u8> {
    let percent = percent.clamp(0, 100);
    let (ball, ink) = ball_colors(percent);
    let text = percent.to_string();

    let mut pixels = vec![0u8; 32 * 32 * 4];

    // 抗锯齿圆球
    for y in 0..32 {
        for x in 0..32 {
            let coverage = circle_coverage(x as f32 + 0.5, y as f32 + 0.5);

            if coverage <= 0.0 {
                continue;
            }

            let offset = ((y * 32 + x) * 4) as usize;

            pixels[offset] = ball.0;
            pixels[offset + 1] = ball.1;
            pixels[offset + 2] = ball.2;
            pixels[offset + 3] = (coverage * 255.0).round() as u8;
        }
    }

    let height = match text.len() {
        3 => 13,
        2 => 16,
        _ => 19,
    };
    let mask = text_mask(&text, height);

    for y in 0..32 {
        for x in 0..32 {
            let alpha = mask[y * 32 + x] as f32 / 255.0;

            if alpha <= 0.0 {
                continue;
            }

            let offset = ((y * 32 + x) * 4) as usize;

            for channel in 0..3 {
                let base = pixels[offset + channel] as f32;
                let ink = [ink.0, ink.1, ink.2][channel] as f32;

                pixels[offset + channel] = (base * (1.0 - alpha) + ink * alpha).round() as u8;
            }
        }
    }

    pixels
}

/// 底色 / 数字颜色：<50 绿色，50-79 淡蓝，80-89 浅红，>=90 深红。
fn ball_colors(percent: i32) -> ((u8, u8, u8), (u8, u8, u8)) {
    if percent >= 90 {
        ((183, 28, 28), (255, 255, 255))
    } else if percent >= 80 {
        ((255, 128, 128), (36, 20, 20))
    } else if percent >= 50 {
        ((96, 176, 250), (18, 30, 44))
    } else {
        ((46, 200, 110), (255, 255, 255))
    }
}

/// 4x4 超采样求圆覆盖率。
fn circle_coverage(x: f32, y: f32) -> f32 {
    const CENTER: f32 = 16.0;
    const RADIUS: f32 = 15.0;

    let mut hits = 0;

    for sy in 0..4 {
        for sx in 0..4 {
            let px = x - 0.5 + (sx as f32 + 0.5) / 4.0;
            let py = y - 0.5 + (sy as f32 + 0.5) / 4.0;
            let dx = px - CENTER;
            let dy = py - CENTER;

            if dx * dx + dy * dy <= RADIUS * RADIUS {
                hits += 1;
            }
        }
    }

    hits as f32 / 16.0
}

/// 用系统字体把数字渲染到 32x32 灰度蒙版，返回每像素覆盖度。
fn text_mask(text: &str, height: i32) -> Vec<u8> {
    let mut mask = vec![0u8; 32 * 32];

    unsafe {
        let dc = CreateCompatibleDC(std::ptr::null_mut());

        if dc.is_null() {
            return mask;
        }

        let info = BitmapInfo {
            header: BitmapInfoHeader {
                size: std::mem::size_of::<BitmapInfoHeader>() as u32,
                width: 32,
                height: -32,
                planes: 1,
                bit_count: 32,
                compression: 0,
                size_image: 32 * 32 * 4,
                x_pels: 0,
                y_pels: 0,
                colors_used: 0,
                colors_important: 0,
            },
            colors: [0],
        };

        let mut bits: *mut c_void = std::ptr::null_mut();
        let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);

        if bitmap.is_null() || bits.is_null() {
            DeleteDC(dc);

            return mask;
        }

        let old_bitmap = SelectObject(dc, bitmap);
        // 700 = FW_BOLD
        let font = create_font(-height, 700);
        let old_font = SelectObject(dc, font);

        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, 0x00FF_FFFF);

        let mut text = wide(text);
        let count = text.len() as i32 - 1;
        let mut rect = Rect::new(0, 0, 32, 32);

        // DT_CENTER | DT_VCENTER | DT_SINGLELINE
        DrawTextW(dc, text.as_mut_ptr(), count, &mut rect, DT_CENTER | DT_VCENTER | DT_SINGLELINE);

        let data = std::slice::from_raw_parts(bits as *const u8, 32 * 32 * 4);

        for index in 0..32 * 32 {
            let offset = index * 4;

            mask[index] = data[offset].max(data[offset + 1]).max(data[offset + 2]);
        }

        SelectObject(dc, old_font);
        SelectObject(dc, old_bitmap);
        DeleteObject(font);
        DeleteObject(bitmap);
        DeleteDC(dc);
    }

    mask
}

/// RGBA 像素 → 32bpp ARGB 图标句柄。
fn create_icon(percent: i32) -> HICON {
    let pixels = paint_icon(percent);

    unsafe {
        let dc = CreateCompatibleDC(std::ptr::null_mut());

        if dc.is_null() {
            return std::ptr::null_mut();
        }

        let info = BitmapInfo {
            header: BitmapInfoHeader {
                size: std::mem::size_of::<BitmapInfoHeader>() as u32,
                width: 32,
                height: -32,
                planes: 1,
                bit_count: 32,
                compression: 0,
                size_image: 32 * 32 * 4,
                x_pels: 0,
                y_pels: 0,
                colors_used: 0,
                colors_important: 0,
            },
            colors: [0],
        };

        let mut bits: *mut c_void = std::ptr::null_mut();
        let color = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);

        if color.is_null() || bits.is_null() {
            DeleteDC(dc);

            return std::ptr::null_mut();
        }

        let target = std::slice::from_raw_parts_mut(bits as *mut u8, 32 * 32 * 4);

        for index in 0..32 * 32 {
            target[index * 4] = pixels[index * 4 + 2];
            target[index * 4 + 1] = pixels[index * 4 + 1];
            target[index * 4 + 2] = pixels[index * 4];
            target[index * 4 + 3] = pixels[index * 4 + 3];
        }

        let empty = [0u8; 32 * 32 / 8];
        let mask = CreateBitmap(32, 32, 1, 1, empty.as_ptr() as *const c_void);

        let icon_info = IconInfo {
            is_icon: 1,
            hotspot_x: 0,
            hotspot_y: 0,
            mask,
            color,
        };

        let icon = CreateIconIndirect(&icon_info);

        DeleteObject(mask);
        DeleteObject(color);
        DeleteDC(dc);

        icon
    }
}
