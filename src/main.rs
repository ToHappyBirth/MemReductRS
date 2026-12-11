#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod sys;
mod taskbar;
mod tray;
mod ui;
mod win;

use ui::APP_TITLE;

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();

    let flags: Vec<String> = arguments
        .iter()
        .map(|argument| argument.trim_start_matches('-').trim_start_matches('/').to_lowercase())
        .collect();

    let wants_help = flags.iter().any(|flag| flag == "help" || flag == "?");
    let wants_clean = flags.iter().any(|flag| flag == "clean" || flag == "clean:full");
    let wants_clean_full = flags.iter().any(|flag| flag == "clean:full");

    if wants_help {
        sys::message_box(
            "可用参数：\r\n\r\n-clean       清理默认内存区域\r\n-clean:full  清理全部内存区域\r\n-diag        显示采集诊断信息",
            APP_TITLE,
            sys::MB_OK | sys::MB_ICONINFORMATION,
        );

        return;
    }

    if flags.iter().any(|flag| flag == "diag") {
        sys::message_box(&sys::diagnostics(), APP_TITLE, sys::MB_OK | sys::MB_ICONINFORMATION);

        return;
    }

    if wants_clean {
        if !sys::is_elevated() {
            let parameters = if wants_clean_full { "-clean:full" } else { "-clean" };
            sys::relaunch_elevated(parameters);

            return;
        }

        sys::enable_cleanup_privileges();

        let mask = if wants_clean_full {
            sys::MASK_ALL
        } else {
            sys::MASK_DEFAULT
        };

        let before = sys::query_memory().physical.used;
        let outcome = sys::clean(mask);
        let after = sys::query_memory().physical.used;
        let released = before.saturating_sub(after);
        let failures = outcome.failures();

        let text = format!(
            "已执行 {} 个清理区域，释放 {}。\r\n卷缓存刷新：{} 个。{}",
            outcome.results.len(),
            sys::format_bytes(released),
            outcome.flushed_volumes,
            if failures.is_empty() {
                String::new()
            } else {
                format!("\r\n\r\n失败 {} 项，首个 NTSTATUS {:#x}", failures.len(), failures[0].1)
            }
        );

        sys::message_box(
            &text,
            APP_TITLE,
            sys::MB_OK
                | if failures.is_empty() {
                    sys::MB_ICONINFORMATION
                } else {
                    sys::MB_ICONWARNING
                },
        );

        return;
    }

    if !sys::acquire_single_instance() {
        sys::activate_existing_window(APP_TITLE);

        return;
    }

    std::process::exit(ui::run());
}
