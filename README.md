# Mem Reduct RS

Windows 内存清理工具 [Mem Reduct](https://github.com/henrypp/memreduct) 的 Rust 重写版。

界面完全由 Win32 + GDI 自绘，**不依赖任何第三方 crate**，release 单文件 exe 约 **280 KB**（含 16/24/32/48/64/256 六档程序图标）。

## 功能

- 实时监控物理内存、页面文件、系统缓存（每秒刷新）
- 清理 8 类内存区域，并刷新卷缓存：
  - 工作集、系统文件缓存、已修改文件缓存、已修改页面列表 `*`
  - 待机列表 `*`、待机列表（无优先级）、注册表缓存、内存列表合并
- 自动清理
  - 超阈值时清理：阈值 20% ~ 90%，滑块刻度 40 / 60
  - 达到阈值（如 90%）后若清理完内存仍高于阈值，会每隔 30 秒自动再清理一次
  - 按周期清理：周期 30 ~ 120 分钟，滑块刻度 60 / 90
  - 自动清理不会弹出进度窗，只在主界面状态栏显示清理结果
  - 周期清理结束后追加一次进程堆压缩（Thunk 堆）；若本次清理已包含工作集清理，堆页已一并释放，则跳过
- 托盘常驻
  - 圆球图标内显示物理内存占用百分比，按占用变色（<50 绿、50~79 淡蓝、80~89 浅红、≥90 深红）
  - 悬停显示提示：物理内存 / 页面文件 / 缓存占用
- 任务栏透明（默认开启）：与 TranslucentTB 的「透明」一致，在桌面、任意窗口、窗口最大化、开始菜单、搜索、任务视图、节电模式等场景下都保持全透明；支持多显示器任务栏，Explorer 重启或主题变化后自动重新应用，取消勾选或退出程序时恢复系统默认外观
- 开机自启、启动时隐藏到托盘（自启通过登录计划任务以最高权限启动，避免提权程序被 UAC 拦截）
- 清理弹窗：屏幕居中置顶，20% 不透明度、10px 圆角、抗锯齿环形进度，完成后显示 OK 并在 1 秒后自动关闭

> **注意**：若勾选带 `*` 的「已修改页面列表」「待机列表」，会明显卡顿一下。

## 托盘交互

| 鼠标操作 | 行为 |
| --- | --- |
| 左键单击 | 无响应 |
| 左键双击 | 立即清理，圆球图标播放旋转扫描动画直到清理结束 |
| 右键 | 弹出菜单：显示/隐藏、立即清理、超阈值时自动清理、按周期自动清理、清理区域、开机自启、任务栏透明、设置…、退出 |

关闭主窗口只会隐藏到托盘，退出请使用托盘菜单的「退出」。

## 环境要求

- Windows 10 / 11（x64 或 arm64）
- Rust 1.85 及以上（edition 2024）
- MSVC 工具链与 Windows SDK（链接阶段需要 `link.exe`）

## 构建与打包

双击 `build.bat`（等价于仅构建 amd64 并打包）：

```bat
build.bat         :: amd64
build.bat all     :: amd64 + arm64
```

脚本产物输出到 `dist\`：

```
dist\MemReductRS-<版本>-amd64.exe
dist\MemReductRS-<版本>-arm64.exe   （仅 all 模式）
dist\MemReductRS-<版本>.zip         （含 exe 与 README）
```

也可以直接用 cargo：

```bat
cargo build --release
:: 产物：target\release\memreduct-rs.exe
```

release 构建会通过 [build.rs](build.rs) 嵌入 `requireAdministrator` 清单，双击即弹 UAC；debug 构建不提权，便于调试界面。

## 命令行参数

| 参数 | 说明 |
| --- | --- |
| `-clean` | 按配置的清理区域执行一次清理（未提权时自动请求提权重启） |
| `-clean:full` | 清理全部内存区域 |
| `-diag` | 弹窗显示采集诊断信息 |
| `-help` | 显示参数说明 |

## 配置文件

- 默认路径：`%APPDATA%\Henry++\Mem Reduct\memreduct.ini`
- **portable 模式**：若 exe 同目录存在 `memreduct.ini`，则读写该文件

键名与原版 Mem Reduct 兼容，常用键：

| 键 | 说明 |
| --- | --- |
| `AutoreductEnable` | 是否启用超阈值自动清理 |
| `AutoreductValue` | 阈值百分比（读取时限制在 20 ~ 90） |
| `AutoreductIntervalEnable` | 是否启用按周期自动清理 |
| `AutoreductIntervalValue` | 周期分钟数（读取时限制在 30 ~ 120） |
| `IsStartMinimized` | 启动时隐藏到托盘 |
| `TaskbarTransparent` | 任务栏透明（默认开启），关闭/退出时恢复系统默认外观 |
| `IsAllowStandbyListCleanup` | 是否允许清理待机列表 |
| `ReductMask2` | 勾选的清理区域位掩码 |
| `StatisticLastReduct` | 上次清理时间戳 |

## 项目结构

| 文件 | 职责 |
| --- | --- |
| [src/main.rs](src/main.rs) | 入口、命令行参数、单实例、提权重启 |
| [src/ui.rs](src/ui.rs) | 主窗口与清理弹窗：消息循环、自绘控件、动画、图层渲染 |
| [src/win.rs](src/win.rs) | user32 / gdi32 / shell32 声明（raw-dylib）与绘图封装 |
| [src/tray.rs](src/tray.rs) | 托盘图标（GDI 绘制圆球与数字）、悬停提示、原生右键菜单 |
| [src/sys.rs](src/sys.rs) | 内存采集、NT 清理接口、权限、自启计划任务、任务栏透明（Win10 回退）、堆压缩、DWM 窗口样式 |
| [src/taskbar.rs](src/taskbar.rs) | 任务栏透明：内嵌注入 DLL 提取、注入 Explorer、命名管道下发开关命令 |
| [taskbar-tap](taskbar-tap/src/lib.rs) | 注入用 DLL：借 XAML 诊断接口替换任务栏背景矩形的 Fill 画刷 |
| [src/config.rs](src/config.rs) | INI 读取/写入、portable 路径解析 |
| [build.rs](build.rs) | 生成图标 / UAC 清单资源并交给链接器嵌入，同时构建内嵌的注入 DLL |
| [assets/app.ico](assets/app.ico) | 16 ~ 256 多尺寸程序图标 |

## 实现说明

- 所有 Win32 API 通过 `#[link(name = "...", kind = "raw-dylib")]` 直接绑定系统 DLL，无需 `windows`/`winapi` crate
- 主窗口使用内存 DC 双缓冲 + `BitBlt`，避免闪烁
- 清理弹窗使用分层窗口：`UpdateLayeredWindow` 提交逐像素**预乘 alpha**，整块底色 20% 不透明，四角 10px 圆角由 alpha 遮罩裁出
- 环形进度按 4×4 子采样覆盖率光栅化，边缘抗锯齿
- release 编译选项：`opt-level = "z"`、`lto = "fat"`、`codegen-units = 1`、`panic = "abort"`、`strip = true`

## 已知限制

- 清理弹窗是“真实透明”而非模糊毛玻璃：Windows 上模糊背景层与逐像素透视无法同时保留
- 清理待机列表等区域需要管理员权限，未提权时相关项会失败（`-clean` 模式会提示失败数量与首个 NTSTATUS）
- Windows 11 的任务栏由 XAML 绘制，`SetWindowCompositionAttribute` 对它无效，透明效果靠把内置 DLL 注入 Explorer 实现；个别杀毒软件可能拦截该注入，此时任务栏会保持系统默认外观
