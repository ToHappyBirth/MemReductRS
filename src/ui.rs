//! Win32 + GDI 自绘界面：主窗口、设置页、清理进度弹窗与消息循环。
//!
//! 所有控件（标签页、复选框、滑块、按钮、进度条、关闭按钮）都是手工绘制与
//! 命中测试，行为与之前的 egui 版本保持一致。

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::config::Config;
use crate::sys::{self, CleanOutcome, MemoryInfo};
use crate::taskbar;
use crate::tray::{Action, Tray, TrayHandle};
use crate::win::*;

pub const APP_TITLE: &str = "Mem Reduct RS";

const CLASS_MAIN: &str = "MemReductRS_Main";
const CLASS_DIALOG: &str = "MemReductRS_Dialog";

const TIMER_TICK: usize = 1;
const TIMER_DIALOG: usize = 2;

pub const WM_TRAY: u32 = WM_APP + 100;
const WM_CLEAN_STEP: u32 = WM_APP + 1;
const WM_CLEAN_DONE: u32 = WM_APP + 2;
/// 后台线程查询完自启状态后回填给 UI。
const WM_AUTORUN: u32 = WM_APP + 3;

const AUTOREDUCT_COOLDOWN: i64 = 30;
const DIALOG_HOLD: Duration = Duration::from_secs(1);
/// 清理超时后先关闭进度弹窗，避免置顶遮挡；此时仍认为清理在进行。
const CLEAN_TIMEOUT: Duration = Duration::from_secs(60);
/// 超过该时长清理仍未返回，则放弃本次清理并允许重新发起（迟到的结果会被丢弃）。
const CLEAN_ABANDON_TIMEOUT: Duration = Duration::from_secs(180);
/// 放弃清理后暂停自动清理的时长，避免内核持续卡死时反复新起线程。
const AUTO_SUPPRESS_AFTER_ABANDON: Duration = Duration::from_secs(600);

// ---------------------------------------------------------------- 配色

const BG_TOP: u32 = rgb(27, 30, 37);
const BG_BOTTOM: u32 = rgb(17, 19, 24);
const TITLE: u32 = rgb(232, 236, 242);
const TEXT: u32 = rgb(210, 215, 222);
const MUTED: u32 = rgb(140, 145, 153);
const WHITE: u32 = rgb(255, 255, 255);
const TICK: u32 = rgb(158, 165, 178);
const SEP: u32 = rgb(48, 52, 60);
const ACCENT: u32 = rgb(86, 142, 236);
const BAR_BG: u32 = rgb(44, 47, 54);
const TRACK_BG: u32 = rgb(48, 52, 59);
const BOX_BG: u32 = rgb(40, 43, 50);
const BOX_BORDER: u32 = rgb(70, 75, 84);
const BOX_BORDER_HOVER: u32 = rgb(110, 118, 132);
const BUTTON: u32 = rgb(56, 60, 68);
const BUTTON_HOVER: u32 = rgb(72, 77, 86);
const BUTTON_DOWN: u32 = rgb(48, 52, 59);
const GREEN: u32 = rgb(61, 220, 132);
const DIALOG_BG: u32 = rgb(28, 30, 35);
// 弹窗圆环：底环浅灰，进度浅绿
const DIALOG_RING: u32 = rgb(190, 196, 205);
const DIALOG_PROGRESS: u32 = rgb(150, 240, 176);

// ---------------------------------------------------------------- 控件

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Home,
    Settings,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Id {
    Close,
    TabHome,
    TabSettings,
    Clean,
    Autorun,
    StartMin,
    Taskbar,
    Region(u8),
    Auto,
    SliderLimit,
    Interval,
    SliderInterval,
    Freeze,
}

#[derive(Clone, Copy)]
enum Row {
    Check(Id, &'static str),
    Region(u8, &'static str),
    Slider(Id),
    Label(&'static str),
    Separator,
    Hint(&'static str),
}

impl Row {
    fn height(self) -> f32 {
        match self {
            Row::Check(..) => 24.0,
            Row::Region(..) => 20.0,
            Row::Slider(_) => 22.0,
            Row::Label(_) => 18.0,
            Row::Separator => 10.0,
            Row::Hint(_) => 34.0,
        }
    }

    fn gap(self) -> f32 {
        match self {
            Row::Check(..) => 4.0,
            Row::Region(..) => 2.0,
            Row::Slider(_) => 6.0,
            Row::Label(_) => 4.0,
            Row::Separator => 2.0,
            Row::Hint(_) => 0.0,
        }
    }
}

#[derive(Clone, Copy)]
enum TrayCmd {
    Clean,
    Menu,
}

/// 需要等可变借用释放后再执行的窗口操作。
///
/// `ShowWindow`、`SendMessage(WM_NCLBUTTONDOWN)`、`SetCapture` 等 API 会同步派发消息，
/// 若此时仍持有 `&mut App`，嵌套的窗口过程会再次构造可变借用（别名 → UB）。
#[derive(Clone, Copy)]
enum Pending {
    Show,
    Hide,
    Capture,
    ReleaseCapture,
    CaptionDrag,
    OpenDialog,
    CloseDialog,
    DestroyMain,
}

struct Item {
    id: Id,
    rect: Rect,
}

// ---------------------------------------------------------------- 状态

pub struct App {
    hwnd: HWND,
    dialog_hwnd: HWND,
    scale: f32,

    config: Config,
    info: MemoryInfo,
    elevated: bool,
    autorun: bool,
    /// 用户手动切换过自启后，忽略启动时后台查询的迟到结果。
    autorun_user_set: bool,
    /// 后台线程查询到的自启状态；消息只做通知，定时器兜底取走。
    autorun_result: Arc<Mutex<Option<bool>>>,
    /// 周期自动清理结束后是否需要压缩进程堆（Thunk 堆）。
    compact_heap_pending: bool,
    start_minimized: bool,
    results: Vec<String>,

    tab: Tab,
    settings_scroll: i32,
    hover: Option<Id>,
    pressed: Option<Id>,
    active_slider: Option<Id>,
    drag_value: u32,

    cleaning: bool,
    clean_started: Option<Instant>,
    clean_generation: u64,
    clean_result: Arc<Mutex<Vec<(u64, CleanOutcome, u64)>>>,
    auto_suppressed_until: Option<Instant>,
    progress: f32,
    target: f32,
    dialog_done: bool,
    done_at: Option<Instant>,

    tray: Option<TrayHandle>,
    fonts: HashMap<(i32, i32), HFONT>,
    last_tray_click: Option<Instant>,
}

impl App {
    fn new() -> Self {
        let config = Config::load();
        let start_minimized = config.get_bool("IsStartMinimized", false);

        Self {
            hwnd: std::ptr::null_mut(),
            dialog_hwnd: std::ptr::null_mut(),
            scale: 1.0,
            info: sys::query_memory(),
            elevated: false,
            autorun: false,
            autorun_user_set: false,
            autorun_result: Arc::new(Mutex::new(None)),
            compact_heap_pending: false,
            start_minimized,
            results: Vec::new(),
            tab: Tab::Home,
            settings_scroll: 0,
            hover: None,
            pressed: None,
            active_slider: None,
            drag_value: 0,
            cleaning: false,
            clean_started: None,
            clean_generation: 0,
            clean_result: Arc::new(Mutex::new(Vec::new())),
            auto_suppressed_until: None,
            progress: 0.0,
            target: 0.0,
            dialog_done: false,
            done_at: None,
            tray: None,
            fonts: HashMap::new(),
            last_tray_click: None,
            config,
        }
    }

    /// DPI 缩放后的像素值。
    fn s(&self, value: f32) -> i32 {
        (value * self.scale).round() as i32
    }

    fn font(&mut self, size: f32, bold: bool) -> HFONT {
        let height = -self.s(size);
        let weight = if bold { 700 } else { 400 };

        if let Some(font) = self.fonts.get(&(height, weight)) {
            return *font;
        }

        let font = create_font(height, weight);

        self.fonts.insert((height, weight), font);

        font
    }

    fn text(&mut self, hdc: HDC, value: &str, rect: Rect, format: u32, color: u32, size: f32, bold: bool) {
        let font = self.font(size, bold);
        let mut rect = rect;

        draw_text(hdc, value, &mut rect, format | DT_NOPREFIX, color, font);
    }

    fn invalidate(&self) {
        unsafe {
            InvalidateRect(self.hwnd, std::ptr::null(), 0);
        }
    }

    /// 分层窗口不走 GDI 绘制，只需校验更新区域后再重新合成。
    fn validate_dialog(&mut self, hwnd: HWND) {
        unsafe {
            let mut paint = PaintStruct::default();

            BeginPaint(hwnd, &mut paint);
            EndPaint(hwnd, &paint);
        }

        self.paint_dialog();
    }

    // ------------------------------------------------------------ 启动

    /// 初始化；返回是否需要显示主窗口（显示动作由调用方在不持有借用时执行）。
    fn setup(&mut self) -> bool {
        self.elevated = sys::is_elevated();

        if self.elevated {
            sys::enable_cleanup_privileges();
        }

        // 查询自启状态要拉一次 schtasks（约 30 ms），放到后台线程，
        // 结果写入共享槽后再发 WM_AUTORUN 通知，避免拖慢窗口首次显示；
        // 即使通知被丢弃，1 秒定时器也会兜底取走结果
        let hwnd = self.hwnd as usize;
        let result = self.autorun_result.clone();

        std::thread::Builder::new()
            .name("autorun".into())
            .spawn(move || {
                let enabled = sys::autorun_enabled();

                if let Ok(mut slot) = result.lock() {
                    *slot = Some(enabled);
                }

                unsafe {
                    PostMessageW(hwnd as HWND, WM_AUTORUN, 0, 0);
                }
            })
            .ok();

        let tip = tooltip(&self.info);

        self.tray = TrayHandle::spawn(self.hwnd, &tip);

        let percent = self.info.physical.percent.round() as i32;

        if let Some(tray) = self.tray.as_ref() {
            tray.update(percent, &tip);
        }

        unsafe {
            SetTimer(self.hwnd, TIMER_TICK, 1000, std::ptr::null());
        }

        if self.config.get_bool("TaskbarTransparent", true) {
            taskbar::set(true);
        }

        !self.start_minimized
    }

    /// 取走后台查询结果并回填自启状态；用户已手动切换过则直接丢弃。
    /// 由 WM_AUTORUN 立即触发，1 秒定时器再兜底一次，避免通知丢失。
    fn apply_autorun_result(&mut self) {
        let value = self.autorun_result.lock().ok().and_then(|mut slot| slot.take());

        if self.autorun_user_set {
            return;
        }

        let Some(enabled) = value else {
            return;
        };

        if self.autorun == enabled {
            return;
        }

        self.autorun = enabled;

        self.invalidate();
    }

    /// 用户手动切换自启：之后丢弃后台查询结果。
    fn mark_autorun_manual(&mut self) {
        self.autorun_user_set = true;

        if let Ok(mut slot) = self.autorun_result.lock() {
            *slot = None;
        }
    }

    // ------------------------------------------------------------ 任务栏透明

    /// 切换任务栏透明；关闭时恢复系统默认外观。
    fn toggle_taskbar(&mut self) {
        let value = !self.config.get_bool("TaskbarTransparent", true);

        self.config.set_bool("TaskbarTransparent", value);
        taskbar::set(value);

        self.invalidate();
    }

    /// Explorer 重启后任务栏会重建，需要由 `taskbar` 重新注入并下发。
    fn sync_taskbar(&mut self) {
        taskbar::sync(self.config.get_bool("TaskbarTransparent", true));
    }

    /// 主题/视觉样式变化后系统可能重置任务栏外观，无条件重新应用一次。
    fn reapply_taskbar(&mut self) {
        if self.config.get_bool("TaskbarTransparent", true) {
            taskbar::set(true);
        }
    }

    // ------------------------------------------------------------ 布局

    fn layout(&self, rc: Rect) -> Vec<Item> {
        let mut items = Vec::new();

        items.push(Item {
            id: Id::Close,
            rect: Rect::new(rc.width() - self.s(36.0), self.s(5.0), self.s(28.0), self.s(24.0)),
        });

        items.push(Item {
            id: Id::TabHome,
            rect: Rect::new(self.s(10.0), self.s(34.0), self.s(46.0), self.s(30.0)),
        });

        items.push(Item {
            id: Id::TabSettings,
            rect: Rect::new(self.s(62.0), self.s(34.0), self.s(46.0), self.s(30.0)),
        });

        match self.tab {
            Tab::Home => items.push(Item {
                id: Id::Clean,
                rect: Rect::new(
                    (rc.width() - self.s(150.0)) / 2,
                    rc.bottom - self.s(10.0) - self.s(32.0),
                    self.s(150.0),
                    self.s(32.0),
                ),
            }),
            Tab::Settings => {
                let view = Rect::new(0, self.s(64.0), rc.width(), rc.bottom);

                for (rect, row) in self.settings_rows(rc) {
                    if !rect.intersects(&view) {
                        continue;
                    }

                    let id = match row {
                        Row::Check(id, _) => id,
                        Row::Region(bit, _) => Id::Region(bit),
                        Row::Slider(id) => id,
                        _ => continue,
                    };

                    items.push(Item {
                        id,
                        rect: Rect {
                            top: rect.top.max(view.top),
                            bottom: rect.bottom.min(view.bottom),
                            ..rect
                        },
                    });
                }
            }
        }

        items
    }

    fn settings_rows(&self, rc: Rect) -> Vec<(Rect, Row)> {
        let width = rc.width() - self.s(20.0);
        let mut y = self.s(64.0) + self.s(4.0) - self.settings_scroll;
        let mut rows = Vec::new();

        for row in settings_row_list() {
            let height = self.s(row.height());
            let rect = Rect::new(self.s(10.0), y, width, height);

            rows.push((rect, row));

            y += height + self.s(row.gap());
        }

        rows
    }

    fn settings_content_height(&self) -> i32 {
        settings_row_list()
            .into_iter()
            .map(|row| self.s(row.height()) + self.s(row.gap()))
            .sum()
    }

    fn max_scroll(&self, rc: Rect) -> i32 {
        (self.settings_content_height() - (rc.bottom - self.s(64.0))).max(0)
    }

    fn hit_test(&self, x: i32, y: i32) -> Option<Id> {
        let rc = client_rect(self.hwnd);

        self.layout(rc)
            .into_iter()
            .find(|item| item.rect.contains(x, y))
            .map(|item| item.id)
    }

    // ------------------------------------------------------------ 绘制

    fn paint_main(&mut self) {
        unsafe {
            let mut paint = PaintStruct::default();
            let hdc = BeginPaint(self.hwnd, &mut paint);
            let rc = client_rect(self.hwnd);
            let memory = CreateCompatibleDC(hdc);
            let bitmap = CreateCompatibleBitmap(hdc, rc.width(), rc.height());

            if !memory.is_null() && !bitmap.is_null() {
                let old = SelectObject(memory, bitmap);

                self.draw_main(memory, rc);

                BitBlt(hdc, 0, 0, rc.width(), rc.height(), memory, 0, 0, SRCCOPY);

                SelectObject(memory, old);
                DeleteObject(bitmap);
            } else if !bitmap.is_null() {
                // 内存 DC 创建失败时也不能丢掉已创建的位图
                DeleteObject(bitmap);
            }

            if !memory.is_null() {
                DeleteDC(memory);
            }

            EndPaint(self.hwnd, &paint);
        }
    }

    fn draw_main(&mut self, hdc: HDC, rc: Rect) {
        let items = self.layout(rc);

        self.draw_background(hdc, rc);

        // 标题栏
        self.text(
            hdc,
            APP_TITLE,
            Rect::new(self.s(12.0), 0, rc.width() - self.s(56.0), self.s(34.0)),
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            TITLE,
            13.0,
            true,
        );

        let close = rect_of(&items, Id::Close);
        let close_hover = self.hover == Some(Id::Close);
        let close_pressed = self.pressed == Some(Id::Close);

        // 与「立即清理」按钮一致的悬停 / 按下底色
        if close_hover || close_pressed {
            fill_round(
                hdc,
                close,
                self.s(8.0),
                if close_pressed { BUTTON_DOWN } else { BUTTON_HOVER },
            );
        }

        let color = if close_hover || close_pressed { WHITE } else { MUTED };
        let offset = self.s(5.0);
        let width = self.s(1.5).max(1);

        line(
            hdc,
            close.center_x() - offset,
            close.center_y() - offset,
            close.center_x() + offset,
            close.center_y() + offset,
            width,
            color,
        );

        line(
            hdc,
            close.center_x() + offset,
            close.center_y() - offset,
            close.center_x() - offset,
            close.center_y() + offset,
            width,
            color,
        );

        // 标签页
        for (id, label) in [(Id::TabHome, "主页"), (Id::TabSettings, "设置")] {
            let rect = rect_of(&items, id);
            let selected = (id == Id::TabHome) == (self.tab == Tab::Home);
            let color = if selected {
                TITLE
            } else if self.hover == Some(id) {
                TEXT
            } else {
                MUTED
            };

            self.text(hdc, label, rect, DT_CENTER | DT_VCENTER | DT_SINGLELINE, color, 11.5, selected);

            if selected {
                fill_round(
                    hdc,
                    Rect::new(rect.left + self.s(10.0), rect.bottom - self.s(3.0), rect.width() - self.s(20.0), self.s(2.0)),
                    self.s(1.0),
                    ACCENT,
                );
            }
        }

        fill_rect(
            hdc,
            Rect::new(0, self.s(64.0), rc.width(), self.s(1.0).max(1)),
            SEP,
        );

        let saved = unsafe { SaveDC(hdc) };

        unsafe {
            IntersectClipRect(hdc, 0, self.s(64.0), rc.width(), rc.bottom);
        }

        match self.tab {
            Tab::Home => self.draw_home(hdc, rc, &items),
            Tab::Settings => self.draw_settings(hdc, rc),
        }

        unsafe {
            RestoreDC(hdc, saved);
        }
    }

    fn draw_background(&mut self, hdc: HDC, rc: Rect) {
        const STEPS: i32 = 40;

        let band = (rc.height() / STEPS).max(1);

        for index in 0..STEPS {
            let t = index as f32 / (STEPS - 1) as f32;
            let color = mix(BG_TOP, BG_BOTTOM, t);
            let top = index * band;
            let height = if index == STEPS - 1 { rc.bottom - top } else { band };

            fill_rect(hdc, Rect::new(0, top, rc.width(), height), color);
        }
    }

    fn draw_home(&mut self, hdc: HDC, rc: Rect, items: &[Item]) {
        let info = self.info;
        let groups = [
            ("物理内存", info.physical),
            ("页面文件", info.page_file),
            ("系统缓存", info.system_cache),
        ];

        let mut y = self.s(70.0);

        for (label, usage) in groups {
            let color = usage_color(usage.percent);
            let percent = format!("{:.0}%", usage.percent);

            self.text(
                hdc,
                label,
                Rect::new(self.s(12.0), y, self.s(180.0), self.s(16.0)),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                TEXT,
                11.5,
                true,
            );

            self.text(
                hdc,
                &percent,
                Rect::new(self.s(70.0), y, rc.width() - self.s(82.0), self.s(16.0)),
                DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
                color,
                11.5,
                true,
            );

            let bar = Rect::new(self.s(12.0), y + self.s(17.0), rc.width() - self.s(24.0), self.s(6.0));

            fill_round(hdc, bar, self.s(3.0), BAR_BG);

            let filled = (bar.width() as f32 * (usage.percent.clamp(0.0, 100.0) / 100.0)).round() as i32;

            if filled > 0 {
                fill_round(hdc, Rect::new(bar.left, bar.top, filled, bar.height()), self.s(3.0), color);
            }

            let size = format!("{} / {}", sys::format_bytes(usage.used), sys::format_bytes(usage.total));

            self.text(
                hdc,
                &size,
                Rect::new(self.s(12.0), y + self.s(25.0), rc.width() - self.s(24.0), self.s(15.0)),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                MUTED,
                9.5,
                false,
            );

            y += self.s(50.0);
        }

        // 权限与状态
        let (label, color) = if self.elevated {
            ("管理员权限", rgb(90, 200, 140))
        } else {
            ("普通权限", rgb(214, 166, 74))
        };

        self.text(
            hdc,
            label,
            Rect::new(self.s(12.0), y, rc.width() - self.s(24.0), self.s(16.0)),
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            color,
            10.5,
            false,
        );

        // 清理记录：时间 + 释放量，只保留最近 5 条，按时间正序
        let mut line_y = y + self.s(20.0);

        if !self.elevated {
            self.text(
                hdc,
                "未提权：部分内存区域无法清理",
                Rect::new(self.s(12.0), line_y, rc.width() - self.s(24.0), self.s(16.0)),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                MUTED,
                10.0,
                false,
            );

            line_y += self.s(18.0);
        }

        let records = self.results.clone();

        for record in &records {
            self.text(
                hdc,
                record,
                Rect::new(self.s(12.0), line_y, rc.width() - self.s(24.0), self.s(16.0)),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                MUTED,
                9.5,
                false,
            );

            line_y += self.s(16.0);
        }

        // 立即清理
        let button = rect_of(items, Id::Clean);
        let background = if self.pressed == Some(Id::Clean) {
            BUTTON_DOWN
        } else if self.hover == Some(Id::Clean) {
            BUTTON_HOVER
        } else {
            BUTTON
        };

        fill_round(hdc, button, self.s(8.0), background);
        self.text(
            hdc,
            "立即清理",
            button,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            WHITE,
            14.0,
            true,
        );
    }

    fn draw_settings(&mut self, hdc: HDC, rc: Rect) {
        for (rect, row) in self.settings_rows(rc) {
            if rect.top > rc.bottom || rect.bottom < self.s(64.0) {
                continue;
            }

            match row {
                Row::Separator => fill_rect(
                    hdc,
                    Rect::new(rect.left, rect.center_y(), rect.width(), self.s(1.0).max(1)),
                    SEP,
                ),
                Row::Label(text) => self.text(
                    hdc,
                    text,
                    rect,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                    TITLE,
                    12.0,
                    true,
                ),
                Row::Check(id, label) => self.draw_check(hdc, rect, id, label),
                Row::Region(bit, label) => self.draw_check(hdc, rect, Id::Region(bit), label),
                Row::Slider(id) => self.draw_slider(hdc, rect, id),
                Row::Hint(text) => self.text(hdc, text, rect, DT_LEFT | DT_WORDBREAK, MUTED, 9.5, false),
            }
        }

        self.draw_scrollbar(hdc, rc);
    }

    fn draw_scrollbar(&mut self, hdc: HDC, rc: Rect) {
        let max = self.max_scroll(rc);

        if max <= 0 {
            return;
        }

        let view_top = self.s(64.0);
        let view_height = rc.bottom - view_top;
        let track = Rect::new(rc.width() - self.s(6.0), view_top + self.s(4.0), self.s(3.0), view_height - self.s(8.0));
        let content = self.settings_content_height();
        let thumb_height = ((track.height() as f32 * view_height as f32 / content as f32) as i32).max(self.s(24.0));
        let travel = (track.height() - thumb_height).max(0);
        let offset = if max > 0 { (self.settings_scroll as f32 / max as f32 * travel as f32) as i32 } else { 0 };

        if offset < 0 {
            return;
        }

        fill_round(hdc, track, self.s(2.0), rgb(36, 39, 45));
        fill_round(
            hdc,
            Rect::new(track.left, track.top + offset, track.width(), thumb_height),
            self.s(2.0),
            rgb(78, 84, 96),
        );
    }

    fn draw_check(&mut self, hdc: HDC, rect: Rect, id: Id, label: &str) {
        let checked = self.checked(id);
        let hovered = self.hover == Some(id);
        let size = self.s(14.0);
        let box_rect = Rect::new(rect.left + self.s(2.0), rect.center_y() - size / 2, size, size);

        if checked {
            fill_round(hdc, box_rect, self.s(4.0), ACCENT);

            let width = self.s(2.0).max(1);

            line(
                hdc,
                box_rect.left + self.s(3.0),
                box_rect.top + self.s(7.0),
                box_rect.left + self.s(6.0),
                box_rect.top + self.s(10.0),
                width,
                WHITE,
            );
            line(
                hdc,
                box_rect.left + self.s(6.0),
                box_rect.top + self.s(10.0),
                box_rect.left + self.s(11.0),
                box_rect.top + self.s(4.0),
                width,
                WHITE,
            );
        } else {
            fill_round(hdc, box_rect, self.s(4.0), BOX_BG);
            stroke_round(
                hdc,
                box_rect,
                self.s(4.0),
                if hovered { BOX_BORDER_HOVER } else { BOX_BORDER },
            );
        }

        let text_rect = Rect::new(
            box_rect.right + self.s(8.0),
            rect.top,
            (rect.right - box_rect.right - self.s(8.0)).max(0),
            rect.height(),
        );

        self.text(
            hdc,
            label,
            text_rect,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            if hovered { TITLE } else { TEXT },
            11.0,
            false,
        );
    }

    fn draw_slider(&mut self, hdc: HDC, rect: Rect, id: Id) {
        let (min, max) = slider_range(id);
        let value = self.slider_value(id);
        let left = rect.left + self.s(6.0);
        let right = rect.right - self.s(70.0);
        let center = rect.center_y();
        let track = Rect::new(left, center - self.s(2.0), (right - left).max(1), self.s(4.0));

        fill_round(hdc, track, self.s(2.0), TRACK_BG);

        let fraction = (value.saturating_sub(min) as f32 / (max - min) as f32).clamp(0.0, 1.0);
        let knob = left + ((right - left) as f32 * fraction) as i32;

        if knob > left {
            fill_round(hdc, Rect::new(left, center - self.s(2.0), knob - left, self.s(4.0)), self.s(2.0), ACCENT);
        }

        // 刻度线：点上去会吸附到刻度值
        let tick_width = self.s(2.0).max(1);
        let tick_rect = Rect::new(0, center - self.s(5.0), tick_width, self.s(10.0));

        for tick in slider_ticks(id) {
            let tick_x = tick_position(id, left, right, *tick);

            fill_rect(
                hdc,
                Rect {
                    left: tick_x - tick_width / 2,
                    right: tick_x - tick_width / 2 + tick_width,
                    ..tick_rect
                },
                TICK,
            );
        }

        fill_circle(hdc, knob, center, self.s(6.0), WHITE);

        let label = if id == Id::SliderLimit {
            format!("{} %", value)
        } else {
            format!("{} 分钟", value)
        };

        self.text(
            hdc,
            &label,
            Rect::new(right + self.s(6.0), rect.top, rect.right - right - self.s(6.0), rect.height()),
            DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
            TEXT,
            10.0,
            false,
        );
    }

    /// 弹窗用分层窗口渲染：整块底色统一 20% 不透明度，四角 10px 圆角。
    fn paint_dialog(&mut self) {
        if self.dialog_hwnd.is_null() {
            return;
        }

        let width = self.s(200.0);
        let height = self.s(200.0);
        let radius = self.s(10.0);

        unsafe {
            let screen = GetDC(std::ptr::null_mut());

            if screen.is_null() {
                return;
            }

            let memory = CreateCompatibleDC(screen);
            let info = BitmapInfo {
                header: BitmapInfoHeader {
                    size: std::mem::size_of::<BitmapInfoHeader>() as u32,
                    width,
                    height: -height,
                    planes: 1,
                    bit_count: 32,
                    compression: 0,
                    size_image: (width * height * 4) as u32,
                    x_pels: 0,
                    y_pels: 0,
                    colors_used: 0,
                    colors_important: 0,
                },
                colors: [0],
            };

            let mut bits: *mut c_void = std::ptr::null_mut();
            let bitmap = CreateDIBSection(memory, &info, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);

            if !memory.is_null() && !bitmap.is_null() && !bits.is_null() {
                let old = SelectObject(memory, bitmap);

                // 清零后 alpha 字节只由抗锯齿圆环写入，GDI 绘制不会改动它
                std::ptr::write_bytes(bits, 0, (width * height * 4) as usize);

                self.draw_dialog(memory, bits as *mut u8, Rect::new(0, 0, width, height));
                finish_dialog_alpha(bits as *mut u8, width, height, radius);

                let mut window = Rect::default();

                GetWindowRect(self.dialog_hwnd, &mut window);

                let mut destination = Point { x: window.left, y: window.top };
                let mut source = Point { x: 0, y: 0 };
                let size = Size { cx: width, cy: height };
                let blend = BlendFunction {
                    blend_op: 0,
                    blend_flags: 0,
                    source_constant_alpha: 255,
                    alpha_format: 1,
                };

                UpdateLayeredWindow(
                    self.dialog_hwnd,
                    screen,
                    &mut destination,
                    &size,
                    memory,
                    &mut source,
                    0,
                    &blend,
                    ULW_ALPHA,
                );

                SelectObject(memory, old);
                DeleteObject(bitmap);
            }

            if !memory.is_null() {
                DeleteDC(memory);
            }

            ReleaseDC(std::ptr::null_mut(), screen);
        }
    }

    fn draw_dialog(&mut self, hdc: HDC, bits: *mut u8, rc: Rect) {
        fill_rect(hdc, rc, DIALOG_BG);

        let done = self.dialog_done && self.progress >= 100.0;
        let title = if done { "清理完成" } else { "清理内存…" };

        self.text(
            hdc,
            title,
            Rect::new(0, self.s(12.0), rc.width(), self.s(20.0)),
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            TITLE,
            12.0,
            false,
        );

        let center_x = rc.center_x() as f32;
        let center_y = (rc.center_y() + self.s(12.0)) as f32;
        let radius = self.s(54.0) as f32;
        let width = self.s(6.0) as f32;

        // 底环与进度弧都用覆盖率抗锯齿绘制，避免 GDI 折线的锯齿边
        draw_ring_aa(
            bits,
            rc.width(),
            rc.height(),
            center_x,
            center_y,
            radius,
            width,
            DIALOG_RING,
            -std::f32::consts::FRAC_PI_2,
            std::f32::consts::TAU,
        );

        let fraction = (self.progress / 100.0).clamp(0.0, 1.0);

        if fraction > 0.001 {
            draw_ring_aa(
                bits,
                rc.width(),
                rc.height(),
                center_x,
                center_y,
                radius,
                width,
                DIALOG_PROGRESS,
                -std::f32::consts::FRAC_PI_2,
                fraction * std::f32::consts::TAU,
            );
        }

        let (label, size) = if done {
            ("OK".to_string(), 28.0)
        } else {
            (format!("{:.0}%", self.progress), 26.0)
        };

        self.text(
            hdc,
            &label,
            Rect::new(0, center_y as i32 - self.s(18.0), rc.width(), self.s(36.0)),
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            GREEN,
            size,
            true,
        );
    }

    // ------------------------------------------------------------ 交互

    fn checked(&self, id: Id) -> bool {
        match id {
            Id::Autorun => self.autorun,
            Id::StartMin => self.config.get_bool("IsStartMinimized", false),
            Id::Taskbar => self.config.get_bool("TaskbarTransparent", true),
            Id::Region(bit) => self.config.reduct_mask() & bit != 0,
            Id::Auto => self.config.get_bool("AutoreductEnable", false),
            Id::Interval => self.config.get_bool("AutoreductIntervalEnable", false),
            Id::Freeze => self.config.get_bool("IsAllowStandbyListCleanup", false),
            _ => false,
        }
    }

    fn slider_value(&self, id: Id) -> u32 {
        if self.active_slider == Some(id) {
            return self.drag_value;
        }

        match id {
            Id::SliderLimit => self.config.limit(),
            _ => self.config.interval(),
        }
    }

    fn value_from_x(&self, id: Id, rect: Rect, x: i32) -> u32 {
        let (min, max) = slider_range(id);
        let left = rect.left + self.s(6.0);
        let right = rect.right - self.s(70.0);

        // 靠近刻度时直接吸附到刻度值，方便一键点选
        for tick in slider_ticks(id) {
            if (x - tick_position(id, left, right, *tick)).abs() <= self.s(5.0) {
                return *tick;
            }
        }

        let fraction = if right <= left {
            0.0
        } else {
            ((x - left) as f32 / (right - left) as f32).clamp(0.0, 1.0)
        };

        ((min as f32 + fraction * (max - min) as f32).round() as u32).clamp(min, max)
    }

    fn on_lbutton_down(&mut self, x: i32, y: i32) -> Option<Pending> {
        let rc = client_rect(self.hwnd);
        let items = self.layout(rc);
        let hit = items
            .iter()
            .find(|item| item.rect.contains(x, y))
            .map(|item| (item.rect, item.id));

        match hit {
            Some((rect, id @ (Id::SliderLimit | Id::SliderInterval))) => {
                self.active_slider = Some(id);
                self.drag_value = self.value_from_x(id, rect, x);
                self.invalidate();

                Some(Pending::Capture)
            }
            Some((_, id)) => {
                self.pressed = Some(id);
                self.invalidate();

                None
            }
            None => {
                if y < self.s(34.0) {
                    // 标题区域拖动窗口，实际调用放到借用释放之后
                    return Some(Pending::CaptionDrag);
                }

                None
            }
        }
    }

    fn on_lbutton_up(&mut self, x: i32, y: i32) -> Option<Pending> {
        if let Some(id) = self.active_slider.take() {
            match id {
                Id::SliderLimit => self.config.set_u32("AutoreductValue", self.drag_value),
                Id::SliderInterval => self.config.set_u32("AutoreductIntervalValue", self.drag_value),
                _ => {}
            }

            self.invalidate();

            return Some(Pending::ReleaseCapture);
        }

        let pressed = self.pressed.take();
        let mut pending = None;

        if let Some(pressed) = pressed {
            if self.hit_test(x, y) == Some(pressed) {
                pending = self.activate(pressed);
            }

            self.invalidate();
        }

        pending
    }

    fn on_mouse_move(&mut self, x: i32, y: i32) {
        if let Some(id) = self.active_slider {
            let rc = client_rect(self.hwnd);

            if let Some((rect, _)) = self.settings_rows(rc).into_iter().find(|(_, row)| match row {
                Row::Slider(slider) => *slider == id,
                _ => false,
            }) {
                self.drag_value = self.value_from_x(id, rect, x);
                self.invalidate();
            }

            return;
        }

        let hit = self.hit_test(x, y);

        if hit != self.hover {
            self.hover = hit;
            self.invalidate();
        }
    }

    fn on_mouse_wheel(&mut self, wparam: usize) {
        if self.tab != Tab::Settings {
            return;
        }

        let delta = (((wparam as u32) >> 16) & 0xFFFF) as i16 as i32;
        let rc = client_rect(self.hwnd);
        let max = self.max_scroll(rc);
        let step = self.s(48.0);

        self.settings_scroll = (self.settings_scroll - delta / 120 * step).clamp(0, max);
        self.invalidate();
    }

    fn on_set_cursor(&mut self, lparam: isize) -> bool {
        if (lparam as u32 & 0xFFFF) as usize != HTCLIENT {
            return false;
        }

        let mut point = Point::default();

        unsafe {
            GetCursorPos(&mut point);
            ScreenToClient(self.hwnd, &mut point);
        }

        let cursor = if self.hit_test(point.x, point.y).is_some() {
            unsafe { LoadCursorW(std::ptr::null_mut(), make_int_resource(IDC_HAND)) }
        } else {
            unsafe { LoadCursorW(std::ptr::null_mut(), make_int_resource(IDC_ARROW)) }
        };

        unsafe {
            SetCursor(cursor);
        }

        true
    }

    fn activate(&mut self, id: Id) -> Option<Pending> {
        let mut pending = None;

        match id {
            Id::Close => return Some(Pending::Hide),
            Id::TabHome => self.tab = Tab::Home,
            Id::TabSettings => self.tab = Tab::Settings,
            Id::Clean => {
                if self.start_clean(false) {
                    pending = Some(Pending::OpenDialog);
                }
            }
            Id::Autorun => {
                let value = !self.autorun;

                self.mark_autorun_manual();

                if sys::set_autorun(value) {
                    self.autorun = value;
                }
            }
            Id::StartMin => {
                let value = !self.config.get_bool("IsStartMinimized", false);
                self.config.set_bool("IsStartMinimized", value);
            }
            Id::Taskbar => self.toggle_taskbar(),
            Id::Region(bit) => {
                let mask = self.config.reduct_mask();
                self.config.set_reduct_mask(mask ^ bit);
            }
            Id::Auto => {
                let value = !self.config.get_bool("AutoreductEnable", false);
                self.config.set_bool("AutoreductEnable", value);
            }
            Id::Interval => {
                let value = !self.config.get_bool("AutoreductIntervalEnable", false);
                self.config.set_bool("AutoreductIntervalEnable", value);
            }
            Id::Freeze => {
                let value = !self.config.get_bool("IsAllowStandbyListCleanup", false);
                self.config.set_bool("IsAllowStandbyListCleanup", value);
            }
            Id::SliderLimit | Id::SliderInterval => {}
        }

        self.invalidate();

        pending
    }

    // ------------------------------------------------------------ 窗口

    /// 跟随系统 DPI 变化更新缩放，并释放旧的字体句柄。
    /// 返回系统建议的窗口矩形，由调用方在借用释放后执行 `SetWindowPos`。
    fn on_dpi_changed(&mut self, wparam: usize, lparam: isize) -> Option<Rect> {
        let dpi = (wparam & 0xFFFF) as u32;

        if dpi == 0 {
            return None;
        }

        self.scale = dpi as f32 / 96.0;

        for (_, font) in self.fonts.drain() {
            unsafe {
                DeleteObject(font);
            }
        }

        let suggested = unsafe { *&*(lparam as *const Rect) };

        self.invalidate();

        Some(suggested)
    }

    // ------------------------------------------------------------ 托盘

    fn classify_tray(&mut self, lparam: isize) -> Option<TrayCmd> {
        let event = (lparam as u32) & 0xFFFF;

        match event {
            // 版本 4：单击与双击都只发 NIN_SELECT，用系统双击间隔自行判定。
            // 左键单击不再有任何响应，只有双击才执行清理。
            NIN_SELECT | NIN_KEYSELECT | WM_LBUTTONUP => {
                let now = Instant::now();
                let threshold = Duration::from_millis(unsafe { GetDoubleClickTime() } as u64);

                match self.last_tray_click {
                    Some(previous) if now.duration_since(previous) <= threshold => {
                        self.last_tray_click = None;

                        Some(TrayCmd::Clean)
                    }
                    _ => {
                        self.last_tray_click = Some(now);

                        None
                    }
                }
            }
            // 旧版回调（NIM_SETVERSION 未生效时）
            WM_LBUTTONDBLCLK => {
                self.last_tray_click = None;

                Some(TrayCmd::Clean)
            }
            WM_CONTEXTMENU | WM_RBUTTONUP => Some(TrayCmd::Menu),
            // 中键不提供任何交互
            WM_MBUTTONDOWN | WM_MBUTTONUP | WM_MBUTTONDBLCLK => None,
            _ => None,
        }
    }

    fn handle_action(&mut self, action: Action) -> Option<Pending> {
        let mut pending = None;

        match action {
            Action::ToggleWindow => {
                pending = Some(if unsafe { IsWindowVisible(self.hwnd) } != 0 {
                    Pending::Hide
                } else {
                    Pending::Show
                });
            }
            Action::Clean => {
                if self.start_clean(false) {
                    pending = Some(Pending::OpenDialog);
                }
            }
            Action::Settings => {
                self.tab = Tab::Settings;
                pending = Some(Pending::Show);
            }
            Action::Exit => pending = Some(Pending::DestroyMain),
            Action::ToggleAuto => {
                let value = !self.config.get_bool("AutoreductEnable", false);
                self.config.set_bool("AutoreductEnable", value);
            }
            Action::ToggleInterval => {
                let value = !self.config.get_bool("AutoreductIntervalEnable", false);
                self.config.set_bool("AutoreductIntervalEnable", value);
            }
            Action::ToggleAutorun => {
                let value = !self.autorun;

                self.mark_autorun_manual();

                if sys::set_autorun(value) {
                    self.autorun = value;
                }
            }
            Action::ToggleRegion(bit) => {
                let mask = self.config.reduct_mask();
                self.config.set_reduct_mask(mask ^ bit);
            }
            Action::ToggleTaskbar => self.toggle_taskbar(),
        }

        self.invalidate();

        if let Some(tray) = self.tray.as_ref() {
            tray.update(self.info.physical.percent.round() as i32, &tooltip(&self.info));
        }

        pending
    }

    // ------------------------------------------------------------ 定时器

    fn on_timer(&mut self, id: usize) -> Option<Pending> {
        if id != TIMER_TICK {
            return None;
        }

        self.info = sys::query_memory();

        // 兜底：若 WM_AUTORUN 通知因借用冲突被丢弃，这里补取后台查询结果
        self.apply_autorun_result();

        let mut pending = None;

        // 看门狗：清理长时间无响应时放弃本次清理，恢复可操作状态；迟到的结果按代次号丢弃
        if self.cleaning {
            if let Some(started) = self.clean_started {
                if started.elapsed() >= CLEAN_ABANDON_TIMEOUT {
                    self.cleaning = false;
                    self.clean_started = None;
                    self.clean_generation = self.clean_generation.wrapping_add(1);
                    self.progress = 0.0;
                    self.target = 0.0;
                    self.dialog_done = false;
                    self.done_at = None;
                    self.compact_heap_pending = false;

                    self.stop_clean_animation();

                    let record = format!("[{}] 清理超时，已放弃本次清理", sys::local_timestamp());

                    self.push_result(record);

                    self.auto_suppressed_until = Some(Instant::now() + AUTO_SUPPRESS_AFTER_ABANDON);
                    pending = Some(Pending::CloseDialog);
                }
            }
        }

        if pending.is_none() {
            self.check_autoclean();
        }

        self.sync_taskbar();

        let percent = self.info.physical.percent.round() as i32;
        let tip = tooltip(&self.info);

        if let Some(tray) = self.tray.as_ref() {
            tray.update(percent, &tip);
        }

        self.invalidate();

        pending
    }

    fn check_autoclean(&mut self) {
        if !self.elevated || self.cleaning {
            return;
        }

        // 清理超时被放弃后先暂停自动清理，避免卡死时反复启动新线程
        if let Some(until) = self.auto_suppressed_until {
            if Instant::now() < until {
                return;
            }

            self.auto_suppressed_until = None;
        }

        let elapsed = unix_now() - self.config.tolerance();

        let over_threshold = self.config.get_bool("AutoreductEnable", false)
            && self.info.physical.percent >= self.config.limit() as f32
            && elapsed >= AUTOREDUCT_COOLDOWN;

        let interval_due = self.config.get_bool("AutoreductIntervalEnable", false)
            && elapsed >= self.config.interval() as i64 * 60;

        if over_threshold || interval_due {
            // 周期清理结束后再压缩进程堆；已包含工作集清理时堆页已被一并释放，无需压缩
            self.compact_heap_pending = interval_due;

            self.start_clean(true);
        }
    }

    // ------------------------------------------------------------ 清理

    /// 启动清理线程；返回是否需要弹出进度窗（手动清理需要）。
    fn start_clean(&mut self, auto: bool) -> bool {
        if self.cleaning {
            return false;
        }

        let mask = if auto {
            let mut mask = self.config.reduct_mask();

            if !self.config.get_bool("IsAllowStandbyListCleanup", false) {
                mask &= !sys::MASK_FREEZES;
            }

            mask
        } else {
            self.config.reduct_mask()
        };

        self.cleaning = true;
        self.clean_started = Some(Instant::now());
        self.clean_generation = self.clean_generation.wrapping_add(1);
        self.progress = 0.0;
        self.target = 0.0;
        self.dialog_done = false;
        self.done_at = None;

        // 清理期间托盘圆球播放旋转动画
        if let Some(tray) = self.tray.as_ref() {
            tray.set_animating(true);
        }

        let hwnd = self.hwnd as usize;
        let result = self.clean_result.clone();
        let generation = self.clean_generation;

        std::thread::spawn(move || {
            let before = sys::query_memory().physical.used;

            let outcome = sys::clean_with_progress(mask, |done, total| unsafe {
                PostMessageW(hwnd as HWND, WM_CLEAN_STEP, done, total as isize);
            });

            let after = sys::query_memory().physical.used;
            let released = before.saturating_sub(after);

            // 结果放在共享槽里，避免窗口先销毁时裸指针无人释放；
            // 按代次号存放，超时放弃后的迟到结果不会被误当成新结果
            if let Ok(mut slot) = result.lock() {
                slot.push((generation, outcome, released));

                while slot.len() > 8 {
                    slot.remove(0);
                }
            }

            unsafe {
                PostMessageW(hwnd as HWND, WM_CLEAN_DONE, 0, 0);
            }
        });

        !auto
    }

    /// 停止托盘清理动画，并把图标立即恢复为最新占用率。
    fn stop_clean_animation(&self) {
        if let Some(tray) = self.tray.as_ref() {
            tray.set_animating(false);

            let percent = self.info.physical.percent.round() as i32;

            tray.update(percent, &tooltip(&self.info));
        }
    }

    fn on_clean_step(&mut self, done: usize, total: isize) {
        if !self.cleaning {
            return;
        }

        let total = total as f32;
        let percent = if total <= 0.0 {
            50.0
        } else {
            (done as f32 / total * 100.0).clamp(0.0, 96.0)
        };

        self.target = self.target.max(percent);
    }

    fn on_clean_done(&mut self) {
        let generation = self.clean_generation;
        let data = self.clean_result.lock().ok().and_then(|mut slot| {
            let index = slot.iter().position(|entry| entry.0 == generation)?;

            Some(slot.remove(index))
        });

        let Some((_, outcome, released)) = data else {
            self.compact_heap_pending = false;

            return;
        };

        self.cleaning = false;
        self.clean_started = None;
        self.auto_suppressed_until = None;
        self.info = sys::query_memory();
        self.config.set_tolerance(unix_now());

        self.stop_clean_animation();

        let failures = outcome.failures();
        let timestamp = sys::local_timestamp();

        let record = if failures.is_empty() {
            format!("[{}] 释放 {}", timestamp, sys::format_bytes(released))
        } else {
            format!(
                "[{}] 释放 {}（{} 个区域失败）",
                timestamp,
                sys::format_bytes(released),
                failures.len()
            )
        };

        self.push_result(record);

        // 周期自动清理：再压缩一次进程堆。若本次清理包含工作集清理，
        // 堆页已随工作集一起被释放，无需重复压缩
        if self.compact_heap_pending {
            self.compact_heap_pending = false;

            if self.config.reduct_mask() & sys::MASK_WORKINGSET == 0 {
                sys::compact_heap();
                self.push_result(format!("[{}] 已压缩进程堆（Thunk 堆）", sys::local_timestamp()));
            }
        }

        self.target = 100.0;
        self.dialog_done = true;

        self.invalidate();
    }

    /// 追加一条清理记录，只保留最近 5 条。
    fn push_result(&mut self, record: String) {
        self.results.push(record);

        if self.results.len() > 5 {
            self.results.remove(0);
        }
    }

    fn on_dialog_timer(&mut self) -> bool {
        if self.dialog_hwnd.is_null() {
            return false;
        }

        // 看门狗：清理线程长时间不返回时关闭弹窗，避免置顶遮罩永久停留；
        // 清理状态本身由 1 秒定时器在 CLEAN_ABANDON_TIMEOUT 后复位。
        if self.cleaning {
            if let Some(started) = self.clean_started {
                if started.elapsed() >= CLEAN_TIMEOUT {
                    return true;
                }
            }
        }

        if self.progress < self.target {
            // 逐帧缓动，约 1 秒走完剩余进度
            let step = ((self.target - self.progress) * 0.18).clamp(0.4, 1.8);

            self.progress = (self.progress + step).min(self.target);
        }

        if self.dialog_done && self.progress >= 100.0 && self.done_at.is_none() {
            self.done_at = Some(Instant::now());
        }

        if let Some(done_at) = self.done_at {
            if done_at.elapsed() >= DIALOG_HOLD {
                return true;
            }
        }

        self.paint_dialog();

        false
    }

    fn on_destroy(&mut self) {
        if let Some(tray) = self.tray.as_ref() {
            tray.shutdown();
        }

        // 退出时把任务栏恢复为系统默认外观
        taskbar::shutdown();

        unsafe {
            KillTimer(self.hwnd, TIMER_TICK);
            PostQuitMessage(0);
        }
    }
}

/// 打开清理进度窗。会派发消息的调用都放在不再持有 `App` 借用之后。
unsafe fn open_dialog() {
    unsafe {
    let Some(size) = with_app(|app| {
        if !app.dialog_hwnd.is_null() {
            return None;
        }

        Some((app.s(200.0), app.s(200.0)))
    })
    .flatten()
    else {
        return;
    };

    let (width, height) = size;
    let (x, y) = centered_position(width, height);
    let class = wide(CLASS_DIALOG);
    let title = wide(APP_TITLE);
    let instance = GetModuleHandleW(std::ptr::null());

    let hwnd = CreateWindowExW(
        WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
        class.as_ptr(),
        title.as_ptr(),
        WS_POPUP,
        x,
        y,
        width,
        height,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        instance,
        std::ptr::null_mut(),
    );

    if hwnd.is_null() {
        return;
    }

    with_app(|app| app.dialog_hwnd = hwnd);

    // 开启系统模糊，透过 35% 半透明的窗口内容看到毛玻璃背景
    let _ = sys::prepare_glass(hwnd);

    ShowWindow(hwnd, SW_SHOW);
    SetTimer(hwnd, TIMER_DIALOG, 16, std::ptr::null());

    with_app(|app| app.paint_dialog());
    }
}

/// 关闭清理进度窗。`DestroyWindow` 会同步派发 `WM_DESTROY`，必须在不持有借用时调用。
unsafe fn close_dialog() {
    unsafe {
    let Some(dialog) = with_app(|app| {
        let dialog = app.dialog_hwnd;

        app.dialog_hwnd = std::ptr::null_mut();

        dialog
    }) else {
        return;
    };

    if dialog.is_null() {
        return;
    }

    KillTimer(dialog, TIMER_DIALOG);
    DestroyWindow(dialog);
    }
}

// ---------------------------------------------------------------- 配置行

fn settings_row_list() -> Vec<Row> {
    let mut rows = vec![
        Row::Check(Id::Autorun, "随系统启动"),
        Row::Check(Id::StartMin, "启动时隐藏到托盘"),
        Row::Check(Id::Taskbar, "任务栏透明"),
        Row::Separator,
        Row::Label("要清理的内存区域"),
    ];

    for (bit, label) in sys::REGIONS {
        rows.push(Row::Region(bit, label));
    }

    rows.push(Row::Separator);
    rows.push(Row::Label("自动清理"));
    rows.push(Row::Check(Id::Auto, "超阈值时清理"));
    rows.push(Row::Slider(Id::SliderLimit));
    rows.push(Row::Check(Id::Interval, "按周期清理"));
    rows.push(Row::Slider(Id::SliderInterval));
    rows.push(Row::Check(Id::Freeze, "自动清理也清理待机/已修改列表"));
    rows.push(Row::Hint("关闭窗口只会隐藏到托盘，退出请使用托盘图标右键菜单。"));

    rows
}

fn slider_range(id: Id) -> (u32, u32) {
    if id == Id::SliderLimit { (20, 90) } else { (30, 120) }
}

/// 可以一键点选的刻度。
fn slider_ticks(id: Id) -> &'static [u32] {
    if id == Id::SliderLimit { &[40, 60] } else { &[60, 90] }
}

/// 刻度在滑块上的横向位置。
fn tick_position(id: Id, left: i32, right: i32, tick: u32) -> i32 {
    let (min, max) = slider_range(id);
    let fraction = (tick - min) as f32 / (max - min) as f32;

    left + ((right - left) as f32 * fraction).round() as i32
}

// ---------------------------------------------------------------- 辅助

fn usage_color(percent: f32) -> u32 {
    if percent >= 90.0 {
        rgb(224, 64, 56)
    } else if percent >= 70.0 {
        rgb(222, 140, 24)
    } else {
        rgb(24, 170, 110)
    }
}

fn mix(from: u32, to: u32, t: f32) -> u32 {
    let mut channels = [0u8; 3];

    for (index, channel) in channels.iter_mut().enumerate() {
        let shift = index * 8;
        let a = ((from >> shift) & 0xFF) as f32;
        let b = ((to >> shift) & 0xFF) as f32;

        *channel = (a + (b - a) * t).round() as u8;
    }

    (channels[0] as u32) | ((channels[1] as u32) << 8) | ((channels[2] as u32) << 16)
}

/// 弹窗底色不透明度 20%，其余像素（文字、进度环）保持完全不透明。
const DIALOG_ALPHA: f32 = 0.20;

/// 把绘制结果转换成带 alpha 的 32 位位图：底色 20% 透明、四角 10px 圆角外完全透明。
///
/// `UpdateLayeredWindow` 要求位图是**预乘 alpha**，否则半透明像素会被当成不透明色，
/// 看上去就是一块实心面板（这正是之前没有透视效果的原因）。
fn finish_dialog_alpha(bits: *mut u8, width: i32, height: i32, radius: i32) {
    let bg_red = (DIALOG_BG & 0xFF) as u8;
    let bg_green = ((DIALOG_BG >> 8) & 0xFF) as u8;
    let bg_blue = ((DIALOG_BG >> 16) & 0xFF) as u8;

    let tint = 255.0 * DIALOG_ALPHA;
    let w = width as f32;
    let h = height as f32;

    for y in 0..height {
        for x in 0..width {
            let offset = ((y * width + x) * 4) as usize;

            // 抗锯齿圆环已经按预乘 alpha 写好，直接沿用
            if unsafe { *bits.add(offset + 3) } != 0 {
                continue;
            }

            let blue = unsafe { *bits.add(offset) };
            let green = unsafe { *bits.add(offset + 1) };
            let red = unsafe { *bits.add(offset + 2) };

            let inside = (x >= radius && x < width - radius) || (y >= radius && y < height - radius);
            let coverage = if inside {
                1.0
            } else {
                rounded_coverage(x as f32, y as f32, w, h, radius as f32)
            };

            let background = blue == bg_blue && green == bg_green && red == bg_red;
            let alpha = if background { tint * coverage } else { 255.0 * coverage };
            let alpha = alpha.round().clamp(0.0, 255.0) as u8;

            if alpha < 255 {
                let scale = alpha as f32 / 255.0;

                unsafe {
                    *bits.add(offset) = (blue as f32 * scale).round() as u8;
                    *bits.add(offset + 1) = (green as f32 * scale).round() as u8;
                    *bits.add(offset + 2) = (red as f32 * scale).round() as u8;
                }
            }

            unsafe {
                *bits.add(offset + 3) = alpha;
            }
        }
    }
}

/// 抗锯齿圆环：直接在 32 位位图上按 4x4 覆盖率做 source-over 合成，
/// 结果写入预乘 alpha，`finish_dialog_alpha` 会跳过这些像素。
fn draw_ring_aa(
    bits: *mut u8,
    width: i32,
    height: i32,
    center_x: f32,
    center_y: f32,
    radius: f32,
    thickness: f32,
    color: u32,
    start: f32,
    sweep: f32,
) {
    let half = (thickness * 0.5).max(1.0);
    let source_red = (color & 0xFF) as f32;
    let source_green = ((color >> 8) & 0xFF) as f32;
    let source_blue = ((color >> 16) & 0xFF) as f32;
    let background_red = (DIALOG_BG & 0xFF) as f32 * DIALOG_ALPHA;
    let background_green = ((DIALOG_BG >> 8) & 0xFF) as f32 * DIALOG_ALPHA;
    let background_blue = ((DIALOG_BG >> 16) & 0xFF) as f32 * DIALOG_ALPHA;

    let left = (center_x - radius - half - 1.0).floor().max(0.0) as i32;
    let right = (center_x + radius + half + 1.0).ceil().min(width as f32) as i32;
    let top = (center_y - radius - half - 1.0).floor().max(0.0) as i32;
    let bottom = (center_y + radius + half + 1.0).ceil().min(height as f32) as i32;

    for y in top..bottom {
        for x in left..right {
            let mut hits = 0.0;

            for sy in 0..4 {
                for sx in 0..4 {
                    let px = x as f32 + (sx as f32 + 0.5) * 0.25;
                    let py = y as f32 + (sy as f32 + 0.5) * 0.25;
                    let dx = px - center_x;
                    let dy = py - center_y;
                    let distance = (dx * dx + dy * dy).sqrt();

                    if (distance - radius).abs() > half {
                        continue;
                    }

                    if sweep < std::f32::consts::TAU
                        && (dy.atan2(dx) - start).rem_euclid(std::f32::consts::TAU) > sweep
                    {
                        continue;
                    }

                    hits += 1.0;
                }
            }

            if hits <= 0.0 {
                continue;
            }

            let coverage = hits / 16.0;
            let offset = ((y * width + x) * 4) as usize;

            unsafe {
                // 目标像素：alpha 非 0 说明之前画过圆环（预乘），否则是底色
                let alpha_byte = *bits.add(offset + 3);
                let (dst_red, dst_green, dst_blue, dst_alpha) = if alpha_byte != 0 {
                    (
                        *bits.add(offset + 2) as f32,
                        *bits.add(offset + 1) as f32,
                        *bits.add(offset) as f32,
                        alpha_byte as f32 / 255.0,
                    )
                } else {
                    (
                        background_red,
                        background_green,
                        background_blue,
                        DIALOG_ALPHA,
                    )
                };

                let out_alpha = coverage + dst_alpha * (1.0 - coverage);
                let out_red = source_red * coverage + dst_red * (1.0 - coverage);
                let out_green = source_green * coverage + dst_green * (1.0 - coverage);
                let out_blue = source_blue * coverage + dst_blue * (1.0 - coverage);

                *bits.add(offset) = out_blue.round().clamp(0.0, 255.0) as u8;
                *bits.add(offset + 1) = out_green.round().clamp(0.0, 255.0) as u8;
                *bits.add(offset + 2) = out_red.round().clamp(0.0, 255.0) as u8;
                // 至少为 1，作为“该像素已由抗锯齿圆环处理”的标记
                *bits.add(offset + 3) = (out_alpha * 255.0).round().clamp(1.0, 255.0) as u8;
            }
        }
    }
}

/// 圆角矩形覆盖率（4x4 采样，让圆角边缘有抗锯齿）。
fn rounded_coverage(x: f32, y: f32, width: f32, height: f32, radius: f32) -> f32 {
    let mut hits = 0;

    for sy in 0..4 {
        for sx in 0..4 {
            let px = x + (sx as f32 + 0.5) * 0.25;
            let py = y + (sy as f32 + 0.5) * 0.25;
            let cx = px.clamp(radius, width - radius);
            let cy = py.clamp(radius, height - radius);

            if (px - cx) * (px - cx) + (py - cy) * (py - cy) <= radius * radius {
                hits += 1;
            }
        }
    }

    hits as f32 / 16.0
}

fn tooltip(info: &MemoryInfo) -> String {
    format!(
        "{} — 物理 {:.0}% · 页面文件 {:.0}% · 缓存 {:.0}%",
        APP_TITLE, info.physical.percent, info.page_file.percent, info.system_cache.percent
    )
}

fn rect_of(items: &[Item], id: Id) -> Rect {
    items
        .iter()
        .find(|item| item.id == id)
        .map(|item| item.rect)
        .unwrap_or_default()
}

fn client_rect(hwnd: HWND) -> Rect {
    let mut rect = Rect::default();

    unsafe {
        GetClientRect(hwnd, &mut rect);
    }

    rect
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn point_x(lparam: isize) -> i32 {
    (lparam as u32 & 0xFFFF) as i16 as i32
}

fn point_y(lparam: isize) -> i32 {
    ((lparam as u32 >> 16) & 0xFFFF) as i16 as i32
}

/// 主屏幕工作区正中（逻辑像素已按 DPI 换算）。
fn centered_position(width: i32, height: i32) -> (i32, i32) {
    unsafe {
        let monitor = MonitorFromPoint(Point { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut info = MonitorInfo::default();

        info.size = std::mem::size_of::<MonitorInfo>() as u32;

        if monitor.is_null() || GetMonitorInfoW(monitor, &mut info) == 0 {
            return (100, 100);
        }

        let x = info.work.left + (info.work.width() - width).max(0) / 2;
        let y = info.work.top + (info.work.height() - height).max(0) / 2;

        (x, y)
    }
}

// ---------------------------------------------------------------- 窗口过程

/// 全局状态只用 RefCell 访问：窗口过程每次消息短暂借用，且**绝不跨会派发消息的 API**
/// （ShowWindow / SendMessage / SetCapture / TrackPopupMenu / CreateWindowExW / DestroyWindow …）
/// 持有借用，避免嵌套消息再次构造 `&mut App` 造成别名 UB。
static mut APP: *const RefCell<App> = std::ptr::null();

unsafe fn app_cell() -> Option<&'static RefCell<App>> {
    unsafe {
        if APP.is_null() {
            None
        } else {
            Some(&*APP)
        }
    }
}

/// 借用 App 执行一段不派发消息的逻辑；借用冲突时返回 None（正常路径不应发生）。
unsafe fn with_app<R>(handler: impl FnOnce(&mut App) -> R) -> Option<R> {
    unsafe {
        let cell = app_cell()?;
        let mut app = cell.try_borrow_mut().ok()?;

        Some(handler(&mut app))
    }
}

unsafe fn execute(hwnd: HWND, pending: Pending) {
    unsafe {
        match pending {
            Pending::Show => show_window(hwnd),
            Pending::Hide => hide_window(hwnd),
            Pending::Capture => {
                SetCapture(hwnd);
            }
            Pending::ReleaseCapture => {
                ReleaseCapture();
            }
            Pending::CaptionDrag => {
                ReleaseCapture();
                SendMessageW(hwnd, WM_NCLBUTTONDOWN, HTCAPTION, 0);
            }
            Pending::OpenDialog => open_dialog(),
            Pending::CloseDialog => close_dialog(),
            Pending::DestroyMain => {
                DestroyWindow(hwnd);
            }
        }
    }
}

unsafe fn show_window(hwnd: HWND) {
    unsafe {
        ShowWindow(hwnd, SW_SHOW);

        // 前台锁会让 SetForegroundWindow 失效，先切一次 topmost 强制提到最前
        SetWindowPos(
            hwnd,
            HWND_TOPMOST as HWND,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
        );
        SetWindowPos(
            hwnd,
            HWND_NOTOPMOST as HWND,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE,
        );
        SetForegroundWindow(hwnd);
        InvalidateRect(hwnd, std::ptr::null(), 0);
    }
}

unsafe fn hide_window(hwnd: HWND) {
    unsafe {
        ShowWindow(hwnd, SW_HIDE);
    }
}

unsafe fn handle_tray(hwnd: HWND, lparam: isize) {
    unsafe {
        let Some(cmd) = with_app(|app| app.classify_tray(lparam)).flatten() else {
            return;
        };

        match cmd {
            // 双击圆球直接清理：反馈由托盘图标的旋转动画承担，不弹进度窗
            TrayCmd::Clean => {
                let _ = with_app(|app| {
                    app.start_clean(false);
                });
            }
            TrayCmd::Menu => {
                let Some(menu) = with_app(|app| Tray::build_menu(&app.config, app.autorun)) else {
                    return;
                };

                if let Some(action) = Tray::track_menu(hwnd, menu) {
                    if let Some(pending) = with_app(|app| app.handle_action(action)).flatten() {
                        execute(hwnd, pending);
                    }
                }
            }
        }
    }
}

/// 借用冲突时也要消费 WM_PAINT，避免更新区域残留导致重绘风暴。
unsafe fn drain_paint(hwnd: HWND) {
    unsafe {
        let mut paint = PaintStruct::default();

        BeginPaint(hwnd, &mut paint);
        EndPaint(hwnd, &paint);
    }
}

/// Explorer 重建任务栏时广播的消息编号，只注册一次。
fn taskbar_created_message() -> u32 {
    static MESSAGE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();

    *MESSAGE.get_or_init(|| unsafe { RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) })
}

unsafe extern "system" fn main_proc(hwnd: HWND, message: u32, wparam: usize, lparam: isize) -> isize {
    unsafe {
        // Explorer 重启后会广播 TaskbarCreated，此时托盘图标已经丢失，需要重新挂上
        let created = taskbar_created_message();

        if created != 0 && message == created {
            with_app(|app| {
                if let Some(tray) = app.tray.as_ref() {
                    tray.recreate();
                }
            });

            return 0;
        }

        match message {
            WM_PAINT => {
                if with_app(|app| app.paint_main()).is_none() {
                    drain_paint(hwnd);
                }

                0
            }
            WM_ERASEBKGND => 1,
            WM_TIMER => {
                if let Some(pending) = with_app(|app| app.on_timer(wparam)).flatten() {
                    execute(hwnd, pending);
                }

                0
            }
            WM_MOUSEMOVE => {
                with_app(|app| app.on_mouse_move(point_x(lparam), point_y(lparam)));

                0
            }
            WM_LBUTTONDOWN => {
                let pending =
                    with_app(|app| app.on_lbutton_down(point_x(lparam), point_y(lparam))).flatten();

                if let Some(pending) = pending {
                    execute(hwnd, pending);
                }

                0
            }
            WM_LBUTTONUP => {
                let pending =
                    with_app(|app| app.on_lbutton_up(point_x(lparam), point_y(lparam))).flatten();

                if let Some(pending) = pending {
                    execute(hwnd, pending);
                }

                0
            }
            WM_MOUSEWHEEL => {
                with_app(|app| app.on_mouse_wheel(wparam));

                0
            }
            WM_CAPTURECHANGED => {
                with_app(|app| {
                    if app.active_slider.take().is_some() {
                        app.invalidate();
                    }
                });

                0
            }
            WM_SETCURSOR => match with_app(|app| app.on_set_cursor(lparam)) {
                Some(true) => 1,
                _ => DefWindowProcW(hwnd, message, wparam, lparam),
            },
            WM_CLOSE => {
                execute(hwnd, Pending::Hide);

                0
            }
            WM_DESTROY => {
                with_app(|app| app.on_destroy());
                close_dialog();

                0
            }
            WM_DPICHANGED => {
                let suggested = with_app(|app| app.on_dpi_changed(wparam, lparam)).flatten();

                if let Some(suggested) = suggested {
                    SetWindowPos(
                        hwnd,
                        std::ptr::null_mut(),
                        suggested.left,
                        suggested.top,
                        suggested.width(),
                        suggested.height(),
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }

                0
            }
            WM_TRAY => {
                handle_tray(hwnd, lparam);

                0
            }
            WM_THEMECHANGED => {
                with_app(|app| app.reapply_taskbar());

                0
            }
            WM_CLEAN_STEP => {
                with_app(|app| app.on_clean_step(wparam, lparam));

                0
            }
            WM_CLEAN_DONE => {
                with_app(|app| app.on_clean_done());

                0
            }
            WM_AUTORUN => {
                with_app(|app| app.apply_autorun_result());

                0
            }
            _ => DefWindowProcW(hwnd, message, wparam, lparam),
        }
    }
}

unsafe extern "system" fn dialog_proc(hwnd: HWND, message: u32, wparam: usize, lparam: isize) -> isize {
    unsafe {
        match message {
            WM_PAINT => {
                if with_app(|app| app.validate_dialog(hwnd)).is_none() {
                    drain_paint(hwnd);
                }

                0
            }
            WM_ERASEBKGND => 1,
            WM_TIMER => {
                if with_app(|app| app.on_dialog_timer()) == Some(true) {
                    close_dialog();
                }

                0
            }
            _ => DefWindowProcW(hwnd, message, wparam, lparam),
        }
    }
}

fn register_classes(instance: HINSTANCE) -> bool {
    unsafe {
        let cursor = LoadCursorW(std::ptr::null_mut(), make_int_resource(IDC_ARROW));

        // 资源 ID 1 见 build.rs 生成的 RT_GROUP_ICON
        let icon = LoadImageW(
            instance,
            make_int_resource(1),
            IMAGE_ICON,
            GetSystemMetrics(SM_CXICON),
            GetSystemMetrics(SM_CYICON),
            LR_SHARED,
        );
        let icon_small = LoadImageW(
            instance,
            make_int_resource(1),
            IMAGE_ICON,
            GetSystemMetrics(SM_CXSMICON),
            GetSystemMetrics(SM_CYSMICON),
            LR_SHARED,
        );

        let mut main = WndClassExW {
            cb_size: std::mem::size_of::<WndClassExW>() as u32,
            style: 0,
            wnd_proc: main_proc,
            cls_extra: 0,
            wnd_extra: 0,
            instance,
            icon,
            cursor,
            background: std::ptr::null_mut(),
            menu_name: std::ptr::null(),
            class_name: std::ptr::null(),
            icon_small,
        };

        let main_name = wide(CLASS_MAIN);
        main.class_name = main_name.as_ptr();

        if RegisterClassExW(&main) == 0 {
            return false;
        }

        let mut dialog = WndClassExW {
            class_name: std::ptr::null(),
            wnd_proc: dialog_proc,
            ..main
        };

        let dialog_name = wide(CLASS_DIALOG);
        dialog.class_name = dialog_name.as_ptr();

        RegisterClassExW(&dialog) != 0
    }
}

// ---------------------------------------------------------------- 入口

pub fn run() -> i32 {
    unsafe {
        let instance = GetModuleHandleW(std::ptr::null());

        if !register_classes(instance) {
            return 1;
        }

        let app = Box::into_raw(Box::new(RefCell::new(App::new())));
        let scale = GetDpiForSystem() as f32 / 96.0;
        let width = (250.0 * scale).round() as i32;
        let height = (400.0 * scale).round() as i32;
        let (x, y) = centered_position(width, height);
        let class = wide(CLASS_MAIN);
        let title = wide(APP_TITLE);

        APP = app;

        let hwnd = CreateWindowExW(
            WS_EX_APPWINDOW,
            class.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            x,
            y,
            width,
            height,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null_mut(),
        );

        if hwnd.is_null() {
            APP = std::ptr::null();
            drop(Box::from_raw(app));

            return 1;
        }

        // 深色 + 圆角 + 去描边；系统不支持亚克力时同样不影响绘制。
        let _ = sys::prepare_window(hwnd, true);

        let show = {
            let mut app_ref = (*app).borrow_mut();

            app_ref.hwnd = hwnd;

            let dpi = GetDpiForWindow(hwnd);

            if dpi > 0 {
                app_ref.scale = dpi as f32 / 96.0;
            }

            app_ref.setup()
        };

        if show {
            show_window(hwnd);
        }

        let mut message = Msg::default();

        while GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }

        0
    }
}
