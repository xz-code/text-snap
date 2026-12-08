// ═══════════════════════════════════════════════════════════════════════════
//  text-snap · MVP1
//  Windows 全局划词助手：托盘常驻 + 全局快捷键 + UIAutomation 读选中文本 + 弹窗展示
//
//  本期只做 MVP1：托盘 / 快捷键 / UIA 读取 / 弹窗展示 / 复制到剪贴板 / 保存 txt。
//  DeepSeek 对话属于 MVP2：打开 Cargo.toml 的 `ai` feature 后在此接入。
//
//  三条硬约束（贯穿全项目）：
//    · 不用 Windows 钩子
//    · 不读进程内存
//    · 不用剪贴板**读取**选中文本 —— 读取永远只走 UIA。
//      写剪贴板是刻意保留的功能（复制按钮 + 自动复制），不在此约束之内。
// ═══════════════════════════════════════════════════════════════════════════

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autostart;
mod boss;
mod config;
mod minimize;
mod selection;
mod toast;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use tauri::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{
    AppHandle, Emitter, Manager, PhysicalPosition, RunEvent, WebviewUrl, WebviewWindow,
    WebviewWindowBuilder, Window, WindowEvent,
};
use tauri_plugin_clipboard_manager::ClipboardExt;
use tauri_plugin_dialog::{DialogExt, FilePath};
use tauri_plugin_global_shortcut::{
    Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState,
};
use windows_sys::Win32::Foundation::POINT;
use windows_sys::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows_sys::Win32::System::SystemInformation::GetLocalTime;
use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;

/// 弹窗的窗口标签，能力文件里按这个标签授权。
const WIN_LABEL: &str = "main";
/// 设置窗口的标签。按需创建，关掉即销毁。
const SETTINGS_LABEL: &str = "settings";
/// 托盘图标的 id。
const TRAY_ID: &str = "text-snap-tray";
/// 唯一的推送事件：payload 是 `{ event: "ready" | "failed", payload: {...} }`。
/// 用单一事件而不是两个，是为了让前端在加载完成后能一次性取回"最后一次结果"，
/// 避免弹窗刚建好、页面还没加载完就被按键命中导致内容丢失。
const EVT_UPDATE: &str = "selection://update";
/// 设置保存成功后广播，让已经建好的弹窗刷新它显示的快捷键
const EVT_SETTINGS_APPLIED: &str = "settings://applied";
/// 弹窗刚展示后的这段时间不响应「失焦隐藏」，躲开 show() 过程中的焦点抖动
const FOCUS_GRACE_MS: u64 = 300;

struct AppState {
    config: Mutex<config::Config>,
    /// 往 UIA 工作线程投递一次「读取」请求，附带是谁触发的
    reader_tx: Sender<Trigger>,
    /// 弹窗最近一次展示的时间戳（毫秒）
    shown_at: AtomicU64,
    /// 最后一次读取结果，供前端补拉
    last: Mutex<Option<serde_json::Value>>,
}

/// 托盘菜单里需要动态改状态的项：目标应用变化时更新文案，
/// 热键/目标未配置完整时置灰。
struct TrayHandles {
    boss_item: MenuItem<tauri::Wry>,
}

// ───────────────────────────── 入口 ─────────────────────────────

fn main() {
    let result = tauri::Builder::default()
        // 单实例必须第一个注册，官方要求
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            log_line("检测到重复启动，唤起已有实例");
            if let Some(window) = app.get_webview_window(WIN_LABEL) {
                let _ = window.show();
                let _ = window.set_focus();
            }
        }))
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_dialog::init())
        // ⚠️ 这里**故意不调 `.with_handler()`**。
        //
        // 插件文档写着 with_handler 的 handler 会 "be triggered for any and all shortcuts"，
        // 而分发逻辑里它是**无条件再调一次**，不是"没有专属 handler 时才兜底"：
        //
        //     if let Some(h) = &shortcut.handler { h(...) }   // 按键专属
        //     if let Some(h) = &handler         { h(...) }   // 全局：又一次
        //
        // 两条键都用 on_shortcut 各挂各的，全局 handler 留空，
        // 才不会出现"按最小化键结果也触发了一次读取"这种事。
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .invoke_handler(tauri::generate_handler![
            hide_popup,
            copy_text,
            save_text,
            last_selection,
            ui_info,
            open_settings,
            apply_settings,
            pick_folder,
            open_dir,
            hide_toast,
            list_running_apps
        ])
        .setup(setup)
        .on_window_event(on_window_event)
        .build(tauri::generate_context!());

    let app = match result {
        Ok(app) => app,
        Err(err) => {
            log_line(&format!("启动失败：{err}"));
            std::process::exit(1);
        }
    };

    app.run(|app, event| match event {
        // 托盘常驻应用：弹窗关掉不等于退出程序。
        //
        // 但这里有个坑：ExitRequested 的 `code` 字段区分了两种来源 ——
        //   `None`     = 用户交互（最后一个窗口被关掉）
        //   `Some(_)`  = 程序主动调用 AppHandle::exit()，也就是托盘菜单的「退出」
        // 所以只能拦 None，无条件拦会把「退出」一起拦掉，表现就是点了退出毫无反应。
        RunEvent::ExitRequested { code, api, .. } => {
            if code.is_none() {
                api.prevent_exit();
            }
        }
        // 真正退出前把老板键藏起来的其他应用窗口放回去。
        // 这条路径在主线程上，只做 Win32 + 文件 IO，不碰 Tauri API。
        RunEvent::Exit => boss::restore_on_exit(app),
        _ => {}
    });
}

fn setup(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    let handle = app.handle().clone();
    let cfg = config::load();

    log_line(&format!(
        "── 启动 ──  配置 {}  快捷键 {}  老板键 {}  目标 {}  按键弹窗 {}",
        config::path().display(),
        cfg.hotkey,
        cfg.boss_spec().unwrap_or("未启用"),
        cfg.boss_target_spec().unwrap_or("未配置"),
        if cfg.popup_on_hotkey { "开" } else { "关（静默模式）" }
    ));

    // ⓪ 先处理上次崩溃/强杀遗留的隐藏窗口，再创建任何窗口。
    boss::recover_from_previous_run();

    // ① UIA 读取线程：先建好，托盘和快捷键都要往它投递
    let (reader_tx, reader_rx) = mpsc::channel::<Trigger>();
    spawn_reader(handle.clone(), reader_rx);

    app.manage(AppState {
        config: Mutex::new(cfg.clone()),
        reader_tx,
        shown_at: AtomicU64::new(0),
        last: Mutex::new(None),
    });

    // 老板键的 worker 线程。必须 manage 之后才能接收热键投递。
    app.manage(boss::BossState::spawn(handle.clone()));

    // ② 弹窗：提前建好并隐藏。不在按键时才创建，因为 WebView2 冷启动要几百毫秒，
    //    而「按一下立刻出现」是这个工具的核心体验。
    WebviewWindowBuilder::new(app, WIN_LABEL, WebviewUrl::App("index.html".into()))
        .title("text-snap")
        .inner_size(560.0, 440.0)
        .decorations(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .resizable(false)
        .visible(false)
        .focused(false)
        .shadow(true)
        .build()?;

    // ③ 系统托盘
    build_tray(&handle)?;

    // ④ 全局快捷键
    let boss_desc = if boss_configured(&cfg) {
        format!(
            "{}（目标 {}）",
            cfg.boss_spec().unwrap_or("?"),
            cfg.boss_target_spec().unwrap_or("?")
        )
    } else if cfg.boss_spec().is_some() {
        "未注册（目标应用未配置）".to_string()
    } else {
        "未启用".to_string()
    };
    match register_shortcuts(&handle, &cfg) {
        Ok(()) => log_line(&format!(
            "全局快捷键已注册：读取 [{}]，最小化/还原 [{}]，老板键 [{}]",
            cfg.hotkey,
            cfg.minimize_spec().unwrap_or("未设置"),
            boss_desc
        )),
        Err(err) => log_line(&format!("快捷键注册失败：{err}")),
    }

    // ⑤ 通知窗口 + 启动提示
    //
    // create 必须先于 show_startup：窗口先存在，后台的显示线程才有东西可显示。
    // （之前两步顺序是反的，靠线程里 sleep 600ms 隐式保证 —— 已改为显式顺序。）
    if let Err(err) = toast::create(&handle) {
        log_line(&format!(
            "创建通知窗口失败：{err}（本次运行不显示启动提示，其余功能不受影响）"
        ));
    } else if cfg.show_startup_toast {
        toast::show_startup(&handle, &cfg.hotkey);
    }

    Ok(())
}

/// 收起启动提示窗口。`toast.html` 的关闭按钮会调它。
#[tauri::command]
fn hide_toast(app: AppHandle) {
    if let Some(window) = app.get_webview_window(toast::TOAST_LABEL) {
        let _ = window.hide();
    }
}

// ─────────────────────── 全局快捷键 ───────────────────────

/// 这一次读取是谁发起的。
///
/// 静默模式（`config.popup_on_hotkey == false`）**只拦快捷键**：
/// 托盘左键单击和托盘菜单「读取选中文本」都是用户主动去点图标，不弹窗就毫无反馈，
/// 所以它们永远按「弹窗」处理。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trigger {
    /// 全局快捷键
    Hotkey,
    /// 托盘图标左键 / 托盘菜单
    Tray,
}

/// 往工作线程投递一次读取请求。
fn trigger_read(app: &AppHandle, source: Trigger) {
    if let Some(state) = app.try_state::<AppState>() {
        if state.reader_tx.send(source).is_err() {
            log_line("UIA 工作线程已退出，读取请求被丢弃");
        }
    }
}

/// 最小化 ⇄ 还原编辑器，并写日志。托盘菜单和全局快捷键共用这一条路径。
fn toggle_editors() {
    let result = minimize::toggle();

    match result.action {
        minimize::Action::Nothing => {
            log_line("没有检测到 VS Code / Visual Studio 窗口");
            return;
        }
        _ => {}
    }

    let what = match result.action {
        minimize::Action::Minimized => "已最小化",
        minimize::Action::Restored => "已还原",
        _ => return,
    };

    // UIPI 拦截不会报错，只能靠复核发现 —— 这条日志是排障的关键线索
    let suffix = if result.failed > 0 {
        format!(
            "（{}/{} 个没成功：目标程序可能以管理员运行，本程序也需要管理员权限才能控制它）",
            result.failed, result.count
        )
    } else {
        String::new()
    };

    log_line(&format!(
        "{} {} 个编辑器窗口{}",
        what, result.count, suffix
    ));
}

/// 按配置注册全部全局快捷键。**任何一步失败都返回错误，由调用方负责回滚。**
///
/// 两条快捷键**都用 `on_shortcut()` 各挂各的 handler**，不用 `with_handler` 的全局 handler ——
/// 原因见 `main()` 里注册插件那段的注释：全局 handler 对**所有**快捷键都会再触发一次，
/// 叠在一起会导致「按最小化键顺带触发一次读取」。
///
/// 这样还有一个好处：不需要比较 `Shortcut` 的相等性去判断"刚按的是哪个键"。
/// 那个比较不可靠 —— 注册时构造的对象和回调里拿到的对象未必能直接比。
fn register_shortcuts(app: &AppHandle, cfg: &config::Config) -> Result<(), String> {
    let gs = app.global_shortcut();
    gs.unregister_all().ok();

    let read = parse_shortcut(&cfg.hotkey)
        .map_err(|err| format!("读取快捷键「{}」无效：{err}", cfg.hotkey))?;
    gs.on_shortcut(read, |app, _shortcut, event| {
        if event.state() == ShortcutState::Pressed {
            trigger_read(app, Trigger::Hotkey);
        }
    })
    .map_err(|err| format!("「{}」注册失败，可能已被别的程序占用：{err}", cfg.hotkey))?;

    if let Some(spec) = cfg.minimize_spec() {
        let shortcut = parse_shortcut(spec)
            .map_err(|err| format!("最小化/还原快捷键「{spec}」无效：{err}"))?;
        gs.on_shortcut(shortcut, |_app, _shortcut, event| {
            if event.state() == ShortcutState::Pressed {
                toggle_editors();
            }
        })
        .map_err(|err| format!("「{spec}」注册失败，可能已被别的程序占用：{err}"))?;
    }

    // 老板键：热键和目标应用都配置了才注册。放在最后，
    // 即使它失败，读取/最小化两条键依然可用。
    if cfg.boss_spec().is_some() && cfg.boss_target_spec().is_some() {
        if let Some(spec) = cfg.boss_spec() {
            let shortcut =
                parse_shortcut(spec).map_err(|err| format!("老板键「{spec}」无效：{err}"))?;
            gs.on_shortcut(shortcut, |app, _shortcut, event| {
                // WM_HOTKEY 不会因按住而重复（实测），只处理 Pressed 即可。
                if event.state() == ShortcutState::Pressed {
                    boss::toggle(app);
                }
            })
            .map_err(|err| format!("「{spec}」注册失败，可能已被别的程序占用：{err}"))?;
        }
    }

    Ok(())
}

/// 把 `Ctrl+Shift+A` 这样的写法解析成快捷键对象。
fn parse_shortcut(spec: &str) -> anyhow::Result<Shortcut> {
    let mut modifiers = Modifiers::empty();
    let mut key: Option<Code> = None;

    for raw in spec.split('+') {
        let part = raw.trim();
        if part.is_empty() {
            continue;
        }
        match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => modifiers |= Modifiers::CONTROL,
            "shift" => modifiers |= Modifiers::SHIFT,
            "alt" => modifiers |= Modifiers::ALT,
            "win" | "super" | "meta" | "cmd" => modifiers |= Modifiers::SUPER,
            other => {
                if key.is_some() {
                    anyhow::bail!("快捷键里出现了多个主键：{spec}");
                }
                key = Some(parse_code(other)?);
            }
        }
    }

    let key = key.ok_or_else(|| anyhow::anyhow!("快捷键缺少主键，例如 Ctrl+Shift+A"))?;
    if modifiers.is_empty() {
        anyhow::bail!("快捷键至少要有一个修饰键（Ctrl / Shift / Alt / Win），否则会抢走正常输入");
    }
    Ok(Shortcut::new(Some(modifiers), key))
}

/// 按键名 → 物理键位码。
fn parse_code(name: &str) -> anyhow::Result<Code> {
    let upper = name.to_ascii_uppercase();
    let code = match upper.as_str() {
        "A" => Code::KeyA,
        "B" => Code::KeyB,
        "C" => Code::KeyC,
        "D" => Code::KeyD,
        "E" => Code::KeyE,
        "F" => Code::KeyF,
        "G" => Code::KeyG,
        "H" => Code::KeyH,
        "I" => Code::KeyI,
        "J" => Code::KeyJ,
        "K" => Code::KeyK,
        "L" => Code::KeyL,
        "M" => Code::KeyM,
        "N" => Code::KeyN,
        "O" => Code::KeyO,
        "P" => Code::KeyP,
        "Q" => Code::KeyQ,
        "R" => Code::KeyR,
        "S" => Code::KeyS,
        "T" => Code::KeyT,
        "U" => Code::KeyU,
        "V" => Code::KeyV,
        "W" => Code::KeyW,
        "X" => Code::KeyX,
        "Y" => Code::KeyY,
        "Z" => Code::KeyZ,
        "0" => Code::Digit0,
        "1" => Code::Digit1,
        "2" => Code::Digit2,
        "3" => Code::Digit3,
        "4" => Code::Digit4,
        "5" => Code::Digit5,
        "6" => Code::Digit6,
        "7" => Code::Digit7,
        "8" => Code::Digit8,
        "9" => Code::Digit9,
        "F1" => Code::F1,
        "F2" => Code::F2,
        "F3" => Code::F3,
        "F4" => Code::F4,
        "F5" => Code::F5,
        "F6" => Code::F6,
        "F7" => Code::F7,
        "F8" => Code::F8,
        "F9" => Code::F9,
        "F10" => Code::F10,
        "F11" => Code::F11,
        "F12" => Code::F12,
        "SPACE" => Code::Space,
        "ENTER" | "RETURN" => Code::Enter,
        "TAB" => Code::Tab,
        "ESC" | "ESCAPE" => Code::Escape,
        "MINUS" | "-" => Code::Minus,
        "EQUAL" | "=" => Code::Equal,
        "COMMA" | "," => Code::Comma,
        "PERIOD" | "." => Code::Period,
        "SLASH" | "/" => Code::Slash,
        "SEMICOLON" | ";" => Code::Semicolon,
        "QUOTE" | "'" => Code::Quote,
        "BACKQUOTE" | "`" => Code::Backquote,
        "BRACKETLEFT" | "[" => Code::BracketLeft,
        "BRACKETRIGHT" | "]" => Code::BracketRight,
        other => anyhow::bail!("认不出的按键：{other}"),
    };
    Ok(code)
}

// ─────────────────────────── 托盘 ───────────────────────────

fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let cfg = current_config(app);
    let boss_enabled = boss_configured(&cfg);
    let pick = MenuItem::with_id(app, "pick", "读取当前选中文本", true, None::<&str>)?;
    let settings = MenuItem::with_id(app, "settings", "设置…", true, None::<&str>)?;
    let open_dir = MenuItem::with_id(app, "open_dir", "打开保存目录", true, None::<&str>)?;
    let boss = MenuItem::with_id(
        app,
        "boss",
        boss_menu_text(&cfg),
        boss_enabled,
        None::<&str>,
    )?;
    let clear = MenuItem::with_id(
        app,
        "clear_editors",
        "最小化/还原编辑器（截图前清场）",
        true,
        None::<&str>,
    )?;
    let separator = PredefinedMenuItem::separator(app)?;
    let quit = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;

    let menu = Menu::with_items(
        app,
        &[&pick, &settings, &open_dir, &boss, &separator, &clear, &quit],
    )?;

    let mut builder = TrayIconBuilder::with_id(TRAY_ID)
        .menu(&menu)
        // 左键单击直接读取，右键才出菜单 —— 托盘工具的常规手感
        .show_menu_on_left_click(false)
        .tooltip("text-snap · 划词助手")
        .on_menu_event(on_menu)
        .on_tray_icon_event(on_tray_icon);

    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }

    builder.build(app)?;
    app.manage(TrayHandles { boss_item: boss });
    Ok(())
}

fn on_tray_icon(tray: &TrayIcon, event: TrayIconEvent) {
    if let TrayIconEvent::Click {
        button: MouseButton::Left,
        button_state: MouseButtonState::Up,
        ..
    } = event
    {
        trigger_read(tray.app_handle(), Trigger::Tray);
    }
}

fn on_menu(app: &AppHandle, event: MenuEvent) {
    match event.id().as_ref() {
        "pick" => trigger_read(app, Trigger::Tray),

        "settings" => {
            if let Err(err) = show_settings(app) {
                log_line(&format!("打开设置窗口失败：{err}"));
            }
        }

        "open_dir" => {
            let cfg = current_config(app);
            let document_dir = app.path().document_dir().ok();
            let dir = config::resolve_save_dir(&cfg, document_dir.as_deref());
            let _ = std::fs::create_dir_all(&dir);
            if let Err(err) = spawn_explorer(&dir) {
                log_line(&format!("打开目录 {} 失败：{err}", dir.display()));
            }
        }

        "boss" => {
            // 未配置热键或目标应用时菜单项是置灰的。这里再拦一次。
            let cfg = current_config(app);
            if boss_configured(&cfg) {
                boss::toggle(app);
            } else {
                log_line("老板键未配置完整（需要热键 + 目标应用），忽略托盘菜单");
            }
        }

        // 切换式：有窗口开着就收起来，全收起来了就还原
        "clear_editors" => toggle_editors(),

        "quit" => app.exit(0),
        _ => {}
    }
}

pub(crate) fn current_config(app: &AppHandle) -> config::Config {
    app.try_state::<AppState>()
        .map(|state| state.config.lock().unwrap().clone())
        .unwrap_or_default()
}

/// 老板键是否配置完整：热键和目标应用缺一不可。
fn boss_configured(cfg: &config::Config) -> bool {
    cfg.boss_spec().is_some() && cfg.boss_target_spec().is_some()
}

/// 托盘菜单文案跟着目标应用走。
fn boss_menu_text(cfg: &config::Config) -> String {
    match cfg.boss_target_spec() {
        Some(target) if cfg.boss_spec().is_some() => format!("隐藏/恢复 {target}"),
        _ => "隐藏/恢复目标应用（未配置）".to_string(),
    }
}

fn spawn_explorer(path: &std::path::Path) -> std::io::Result<()> {
    std::process::Command::new("explorer").arg(path).spawn().map(|_| ())
}

/// 打开设置窗口。已经开着就只做唤起，不重复创建。
fn show_settings(app: &AppHandle) -> tauri::Result<()> {
    if let Some(window) = app.get_webview_window(SETTINGS_LABEL) {
        let _ = window.show();
        let _ = window.set_focus();
        return Ok(());
    }

    WebviewWindowBuilder::new(app, SETTINGS_LABEL, WebviewUrl::App("settings.html".into()))
        .title("text-snap 设置")
        // 高度从初版的 400 一路加到 700：多了「开机自启」「按键弹窗」「老板键」三组
        .inner_size(540.0, 700.0)
        .min_inner_size(480.0, 400.0)
        .resizable(true)
        .center()
        .build()?;

    Ok(())
}

// ──────────────────────── 弹窗行为 ────────────────────────

/// 失焦即隐藏。刚展示的一小段时间内忽略，避免 show() 过程中的焦点抖动把窗口立刻收掉。
///
/// **只对划词弹窗生效**。设置窗口是常规窗口，跟着一起收掉就没法用了 ——
/// 这个 label 判断不能省。
fn on_window_event(window: &Window, event: &WindowEvent) {
    if window.label() != WIN_LABEL {
        return;
    }
    if let WindowEvent::Focused(false) = event {
        let recently_shown = window
            .try_state::<AppState>()
            .map(|state| now_ms().saturating_sub(state.shown_at.load(Ordering::Relaxed)) < FOCUS_GRACE_MS)
            .unwrap_or(false);
        if !recently_shown && window.is_visible().unwrap_or(false) {
            let _ = window.hide();
        }
    }
}

/// 把弹窗摆到鼠标附近，并做屏幕边缘避让。
fn place_near_cursor(window: &WebviewWindow) {
    let (cursor_x, cursor_y) = cursor_position();
    let (width, height) = match window.outer_size() {
        Ok(size) if size.width > 0 && size.height > 0 => (size.width as i32, size.height as i32),
        _ => (560, 440),
    };

    const GAP: i32 = 8;
    const OFFSET_Y: i32 = 18;

    let mut x = cursor_x - width / 2;
    let mut y = cursor_y + OFFSET_Y;

    if let Some((left, top, w, h)) = monitor_work_area(cursor_x, cursor_y) {
        if x < left + GAP {
            x = left + GAP;
        }
        if x + width > left + w - GAP {
            x = left + w - width - GAP;
        }
        // 光标下面放不下就翻到上面去
        if y + height > top + h - GAP {
            y = cursor_y - height - GAP;
        }
        if y < top + GAP {
            y = top + GAP;
        }
    }

    let _ = window.set_position(PhysicalPosition::new(x, y));
}

fn cursor_position() -> (i32, i32) {
    let mut point = POINT { x: 0, y: 0 };
    unsafe {
        GetCursorPos(&mut point);
    }
    (point.x, point.y)
}

/// 光标所在屏幕的工作区（已避开任务栏）：(left, top, width, height)
fn monitor_work_area(x: i32, y: i32) -> Option<(i32, i32, i32, i32)> {
    unsafe {
        let monitor = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        if monitor.is_null() {
            return None;
        }
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(monitor, &mut info) == 0 {
            return None;
        }
        let work = info.rcWork;
        Some((
            work.left,
            work.top,
            work.right - work.left,
            work.bottom - work.top,
        ))
    }
}

/// 内容先存下来、推给前端，再显示窗口 —— 避免看到上一轮的残影，也顺带解决补拉。
///
/// `clipboard_text` 有值时会**无条件**在弹窗出现前写进剪贴板，用户关掉弹窗就能直接 Ctrl+V。
/// 写失败不影响弹窗展示，只记日志 + 界面上不显示「已复制」徽标。
fn show_popup_with<T: serde::Serialize>(
    app: &AppHandle,
    kind: &str,
    payload: T,
    clipboard_text: Option<String>,
) {
    let frame = publish_selection(app, kind, payload, clipboard_text);

    let Some(window) = app.get_webview_window(WIN_LABEL) else {
        log_line("找不到弹窗窗口");
        return;
    };

    if let Err(err) = window.emit(EVT_UPDATE, frame) {
        log_line(&format!("向前端推送内容失败：{err}"));
    }

    place_near_cursor(&window);
    let _ = window.show();

    if let Some(state) = app.try_state::<AppState>() {
        state.shown_at.store(now_ms(), Ordering::Relaxed);
    }
    let _ = window.set_focus();
}

/// 「写剪贴板 → 存下最后一次结果 → 组织推送帧」，只做后台动作，**不碰窗口**。
///
/// 静默模式要的就是这一段：复制照常发生，但既不显示也不刷新弹窗。
/// 抽出来以后弹窗路径（`show_popup_with`）和静默路径共用同一份逻辑，
/// 不会出现「静默模式不复制」这类分叉。
fn publish_selection<T: serde::Serialize>(
    app: &AppHandle,
    kind: &str,
    payload: T,
    clipboard_text: Option<String>,
) -> serde_json::Value {
    let mut auto_copied = false;
    if let Some(text) = clipboard_text {
        match write_clipboard(app, &text) {
            Ok(()) => auto_copied = true,
            Err(err) => log_line(&format!("自动复制失败：{err}")),
        }
    }

    let frame = serde_json::json!({
        "event": kind,
        "payload": payload,
        "auto_copied": auto_copied,
    });
    if let Some(state) = app.try_state::<AppState>() {
        if let Ok(mut slot) = state.last.lock() {
            *slot = Some(frame.clone());
        }
    }
    frame
}

// ───────────────────── UIA 读取工作线程 ─────────────────────

/// UIA 调用会阻塞几十到几百毫秒，绝不能放在快捷键回调或 Tauri 事件循环线程上。
/// 这里开一条专用线程：UIA 客户端只创建一次反复用，按需读取。
fn spawn_reader(app: AppHandle, rx: Receiver<Trigger>) {
    let spawned = std::thread::Builder::new()
        .name("text-snap-uia".to_string())
        .spawn(move || {
            // 必须在工作线程里创建：UIAutomation::new() 会在这个线程上初始化 COM(MTA)
            let mut reader = selection::Reader::new();

            while let Ok(source) = rx.recv() {
                // 静默模式只对快捷键生效，而且每次都现读配置 ——
                // 保存设置后立刻按新行为走，不用重启程序。
                let silent = source == Trigger::Hotkey && !current_config(&app).popup_on_hotkey;

                let Some(window) = app.get_webview_window(WIN_LABEL) else {
                    continue;
                };

                // 弹窗已经开着 → 这一次按键理解为「收起」
                //
                // 静默模式**不承担这个职责**：按快捷键只做读取+复制，窗口留给它自己失焦隐藏，
                // 免得用户正看着内容、按一下快捷键却把窗口收了。
                if window.is_visible().unwrap_or(false) && !silent {
                    let _ = window.hide();
                    continue;
                }

                match reader.read() {
                    Ok(snapshot) => {
                        log_line(&format!(
                            "读取成功{}：{} / {} 字符",
                            if silent { "（静默模式，不弹窗）" } else { "" },
                            snapshot.process,
                            snapshot.text.chars().count()
                        ));
                        let clipboard_text = snapshot.text.clone();
                        if silent {
                            // 只写剪贴板 + 存结果，窗口一动不动
                            publish_selection(&app, "ready", snapshot, Some(clipboard_text));
                        } else {
                            show_popup_with(&app, "ready", snapshot, Some(clipboard_text));
                        }
                    }
                    Err(failure) => {
                        log_line(&format!(
                            "读取失败{}：{}",
                            if silent { "（静默模式，只记日志）" } else { "" },
                            failure.message
                        ));
                        // 静默模式下连失败也不提示 —— 用户要的是「按一下、复制好、别打扰」，
                        // 通知同样是打扰。失败原因只留在日志里，排查时去翻 text-snap.log。
                        if !silent {
                            show_popup_with(&app, "failed", failure, None);
                        }
                    }
                }
            }
        });

    if let Err(err) = spawned {
        log_line(&format!("创建 UIA 工作线程失败：{err}"));
    }
}

// ───────────────────────── 前端命令 ─────────────────────────

#[tauri::command]
fn hide_popup(window: WebviewWindow) {
    let _ = window.hide();
}

/// 把文本写进系统剪贴板。
///
/// 注意方向：**只写不读**。「不用剪贴板读取选中文本」那条约束依然成立，
/// 写作能力是刻意加的产品功能，不是读取的退路。
#[tauri::command]
fn copy_text(app: AppHandle, content: String) -> Result<(), String> {
    write_clipboard(&app, &content)
}

fn write_clipboard(app: &AppHandle, content: &str) -> Result<(), String> {
    if content.is_empty() {
        return Err("内容为空".to_string());
    }
    app.clipboard()
        .write_text(content)
        .map_err(|err| format!("写剪贴板失败：{err}"))
}

/// 前端加载完成后补拉最后一次结果，避免和「窗口刚建好」撞车丢内容。
#[tauri::command]
fn last_selection(state: tauri::State<'_, AppState>) -> Option<serde_json::Value> {
    state.last.lock().ok().and_then(|slot| slot.clone())
}

#[derive(serde::Serialize, Clone)]
struct UiInfo {
    hotkey: String,
    /// 最小化/还原编辑器的快捷键。空串 = 未设置（不注册）
    minimize_hotkey: String,
    /// 老板键。空串 = 未启用
    boss_hotkey: String,
    /// 老板键目标应用 exe 名。空串 = 未配置
    boss_target: String,
    /// 启动时是否发系统通知
    show_startup_toast: bool,
    /// 按快捷键后是否弹窗。false = 静默模式（只复制到剪贴板，成败都不提示）
    popup_on_hotkey: bool,
    /// 是否已开启开机自启。
    ///
    /// **真值在注册表里，不在 config.json 里** —— 每次现读 `HKCU` 那条 `Run` 值，
    /// 配置文件里不留副本，从根上避免"配置说开、系统说关"的漂移。
    autostart: bool,
    /// 实际生效的保存目录（绝对路径）
    save_dir: String,
    /// 配置文件里写的原始值，空串 = 用默认目录。设置页的输入框显示这个，
    /// 这样"没自定义过"这个状态不会被悄悄改成显式路径。
    save_dir_raw: String,
    /// 是否用了自定义目录（false = 走默认的「文档\text-snap」）
    save_dir_custom: bool,
    /// 目录当前是否存在。不存在不算错，首次保存时会自动创建。
    save_dir_exists: bool,
}

impl UiInfo {
    fn build(app: &AppHandle, cfg: &config::Config) -> Self {
        let document_dir = app.path().document_dir().ok();
        let dir = config::resolve_save_dir(cfg, document_dir.as_deref());
        let raw = cfg.save_dir.clone().unwrap_or_default();
        Self {
            hotkey: cfg.hotkey.clone(),
            minimize_hotkey: cfg.minimize_spec().unwrap_or_default().to_string(),
            boss_hotkey: cfg.boss_spec().unwrap_or_default().to_string(),
            boss_target: cfg.boss_target_spec().unwrap_or_default().to_string(),
            show_startup_toast: cfg.show_startup_toast,
            popup_on_hotkey: cfg.popup_on_hotkey,
            autostart: autostart::RunEntry::app().is_enabled(),
            save_dir: dir.to_string_lossy().into_owned(),
            save_dir_raw: raw.clone(),
            save_dir_custom: !raw.trim().is_empty(),
            save_dir_exists: dir.is_dir(),
        }
    }
}

#[tauri::command]
fn ui_info(app: AppHandle, state: tauri::State<'_, AppState>) -> UiInfo {
    let cfg = current_config(&app);
    let _ = state; // 状态已经在 current_config 里取了，这里只是为了保持签名一致
    UiInfo::build(&app, &cfg)
}

/// 设置页应用下拉框的数据源：当前有可见窗口的 exe 列表。
#[tauri::command]
fn list_running_apps() -> Vec<boss::RunningApp> {
    boss::list_running_apps()
}

#[tauri::command]
fn open_settings(app: AppHandle) -> Result<(), String> {
    show_settings(&app).map_err(|err| format!("打开设置窗口失败：{err}"))
}

/// 保存设置：校验 → 换开机自启 → 换快捷键 → 落盘。
///
/// 三步里任何一步失败都**整体回滚**，别让用户落到"一半生效"的状态：
/// 自启已经写进注册表了却因为快捷键被占用而报错，会让人完全摸不着头脑。
///
/// 快捷键切换用的是「先全摘、再注册、失败回滚」的顺序：
/// 先注册新的再注销旧的看起来更优雅，但注册同一个键会被拒，
/// 判断"新旧是否同一个键"又要依赖 Shortcut 的相等性，不如这样稳。
///
/// 开机自启只在**状态真的变了**时才写注册表：每次保存都无条件重写的话，
/// 一旦注册表写入被安全软件拦下，连"只改快捷键"这种保存都会失败。
#[tauri::command]
fn apply_settings(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    hotkey: String,
    minimize_hotkey: String,
    // 老板键。空 = 关闭该功能
    boss_hotkey: String,
    // 目标应用 exe 名。空 = 未配置目标
    boss_target: String,
    save_dir: String,
    show_startup_toast: bool,
    autostart: bool,
    // 按快捷键后是否弹窗。false = 静默模式，只复制到剪贴板
    popup_on_hotkey: bool,
) -> Result<UiInfo, String> {
    let mut cfg = current_config(&app);
    let previous = cfg.clone();

    cfg.hotkey = hotkey.trim().to_string();
    let minimize = minimize_hotkey.trim();
    cfg.minimize_hotkey = if minimize.is_empty() {
        None
    } else {
        Some(minimize.to_string())
    };
    let boss = boss_hotkey.trim();
    cfg.boss_hotkey = if boss.is_empty() {
        None
    } else {
        Some(boss.to_string())
    };
    cfg.boss_target = boss::normalize_target(&boss_target)?;
    cfg.show_startup_toast = show_startup_toast;
    cfg.popup_on_hotkey = popup_on_hotkey;
    let dir = save_dir.trim();
    cfg.save_dir = if dir.is_empty() {
        None
    } else {
        Some(dir.to_string())
    };

    // 校验：所有快捷键两两不能相同 —— 不拦的话，后注册会失败，
    // 而报错只说"已被别的程序占用"，用户根本想不到是和自己冲突。
    let mut specs: Vec<(&str, &str)> = vec![("读取选中文本", cfg.hotkey.as_str())];
    if let Some(spec) = cfg.minimize_spec() {
        specs.push(("最小化/还原编辑器", spec));
    }
    if let Some(spec) = cfg.boss_spec() {
        specs.push(("老板键", spec));
    }
    for i in 0..specs.len() {
        for j in (i + 1)..specs.len() {
            if specs[i].1.eq_ignore_ascii_case(specs[j].1) {
                return Err(format!(
                    "「{}」和「{}」不能使用同一个快捷键",
                    specs[i].0, specs[j].0
                ));
            }
        }
    }

    // ① 开机自启：写 / 删 `HKCU\...\Run` 里的那条值
    let run_entry = autostart::RunEntry::app();
    let autostart_was = run_entry.is_enabled();
    let autostart_changed = autostart != autostart_was;

    if autostart_changed {
        let exe = std::env::current_exe()
            .map_err(|err| format!("取当前程序路径失败，开机自启未改动：{err}"))?;
        let result = if autostart {
            run_entry.enable(&autostart::autostart_command(&exe))
        } else {
            run_entry.disable()
        };
        // 到这一步其它设置都还没落地，直接返回即可，不用回滚什么
        if let Err(err) = result {
            return Err(format!(
                "开机自启设置失败：{err}（安全软件可能拦下了对启动项的修改）"
            ));
        }
    }

    // 把自启恢复原状。后两步失败时调用。
    let rollback_autostart = || {
        if autostart_changed {
            let _ = if autostart_was {
                let command = std::env::current_exe()
                    .map(|exe| autostart::autostart_command(&exe))
                    .unwrap_or_default();
                run_entry.enable(&command)
            } else {
                run_entry.disable()
            };
        }
    };

    // ② 先换快捷键：任何一步失败都整体回滚，别让用户两头落空
    if let Err(err) = register_shortcuts(&app, &cfg) {
        let _ = register_shortcuts(&app, &previous);
        rollback_autostart();
        return Err(err);
    }

    // ③ 落盘。失败也回滚，保持「配置文件 = 实际行为」
    if let Err(err) = config::save(&cfg) {
        let _ = register_shortcuts(&app, &previous);
        rollback_autostart();
        return Err(format!("写配置文件失败：{err}"));
    }

    if let Ok(mut guard) = state.config.lock() {
        *guard = cfg.clone();
    }

    // 托盘菜单项跟着老板键的目标/启用状态走。
    if let Some(handles) = app.try_state::<TrayHandles>() {
        let _ = handles.boss_item.set_text(boss_menu_text(&cfg));
        let _ = handles.boss_item.set_enabled(boss_configured(&cfg));
    }

    // 激活期间改了目标、清空了热键或清空了目标：先把旧目标恢复，
    // 再保持未激活状态。不要自动去藏新目标（改配置不等于按下老板键）。
    let target_changed = match (previous.boss_target_spec(), cfg.boss_target_spec()) {
        (Some(before), Some(after)) => !before.eq_ignore_ascii_case(after),
        (None, None) => false,
        _ => true,
    };
    if boss::is_active(&app) && (target_changed || !boss_configured(&cfg)) {
        log_line("老板键：目标或配置已变化，先恢复旧目标");
        boss::request_restore(&app);
    }

    log_line(&format!(
        "设置已更新：读取 [{}]，最小化/还原 [{}]，老板键 [{}]，目标应用 [{}]，保存目录 [{}]，启动提示 [{}]，按键弹窗 [{}]，开机自启 [{}]",
        cfg.hotkey,
        cfg.minimize_spec().unwrap_or("<未设置>"),
        cfg.boss_spec().unwrap_or("<未启用>"),
        cfg.boss_target_spec().unwrap_or("<未配置>"),
        cfg.save_dir.as_deref().unwrap_or("<默认>"),
        if cfg.show_startup_toast { "开" } else { "关" },
        if cfg.popup_on_hotkey { "开" } else { "关（静默模式）" },
        if autostart { "开" } else { "关" }
    ));

    let info = UiInfo::build(&app, &cfg);
    let _ = app.emit(EVT_SETTINGS_APPLIED, info.clone());
    Ok(info)
}

/// 弹系统文件夹选择框。必须在非主线程跑 —— 阻塞版在主线程会死锁事件循环，
/// 所以这个命令是 `async`。
#[tauri::command]
async fn pick_folder(app: AppHandle) -> Option<String> {
    let picked = app
        .dialog()
        .file()
        .set_title("选择保存目录")
        .blocking_pick_folder();

    match picked {
        Some(FilePath::Path(path)) => Some(path.to_string_lossy().into_owned()),
        Some(FilePath::Url(url)) => url
            .to_file_path()
            .ok()
            .map(|path| path.to_string_lossy().into_owned()),
        None => None,
    }
}

/// 打开指定目录（设置页里用来当场验证路径对不对）。
#[tauri::command]
fn open_dir(path: String) -> Result<(), String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("路径为空".to_string());
    }
    let dir = std::path::PathBuf::from(trimmed);
    std::fs::create_dir_all(&dir).map_err(|err| format!("创建目录失败：{err}"))?;
    spawn_explorer(&dir).map_err(|err| format!("打开目录失败：{err}"))
}

/// 保存到本地文件。**替代剪贴板复制** —— 全程不碰剪贴板。
#[tauri::command]
fn save_text(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    content: String,
    kind: String,
) -> Result<String, String> {
    if content.trim().is_empty() {
        return Err("内容为空，没什么可保存的".to_string());
    }

    let cfg = state
        .config
        .lock()
        .map_err(|err| format!("配置读取失败：{err}"))?
        .clone();
    let document_dir = app.path().document_dir().ok();
    let dir = config::resolve_save_dir(&cfg, document_dir.as_deref());

    std::fs::create_dir_all(&dir).map_err(|err| format!("创建目录失败：{err}"))?;

    let path = dir.join(build_filename(&content, &kind, &dir));
    let bytes = if kind == "md" {
        content.into_bytes()
    } else {
        // .txt 带 UTF-8 BOM，免得某些编辑器里中文显示成乱码
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(content.as_bytes());
        bytes
    };

    std::fs::write(&path, bytes).map_err(|err| format!("写入失败：{err}"))?;
    log_line(&format!("已保存：{}", path.display()));
    Ok(path.to_string_lossy().into_owned())
}

/// 文件名规则：`20260922_211005_<正文首行前 20 字>.txt`，重名自动加序号。
fn build_filename(content: &str, kind: &str, dir: &std::path::Path) -> String {
    let snippet: String = content
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control() && !r#"\/:*?"<>|"#.contains(*c))
        .take(20)
        .collect();
    let snippet = snippet.trim();

    let stamp = timestamp();
    let base = if snippet.is_empty() {
        format!("{stamp}_snapshot")
    } else {
        format!("{stamp}_{snippet}")
    };
    let ext = if kind == "md" { "md" } else { "txt" };

    let mut candidate = format!("{base}.{ext}");
    let mut index = 2;
    while dir.join(&candidate).exists() {
        candidate = format!("{base}_{index}.{ext}");
        index += 1;
    }
    candidate
}

/// 本地时间戳，形如 `20260922_211005`。用 Win32 取，省掉一个日期库依赖。
fn timestamp() -> String {
    let mut st = unsafe { std::mem::zeroed::<windows_sys::Win32::Foundation::SYSTEMTIME>() };
    unsafe {
        GetLocalTime(&mut st);
    }
    format!(
        "{:04}{:02}{:02}_{:02}{:02}{:02}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
    )
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 托盘程序没有控制台，日志落到 `%APPDATA%\text-snap\text-snap.log`。
fn log_line(message: &str) {
    let _ = std::fs::create_dir_all(config::dir());
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(config::dir().join("text-snap.log"))
    {
        use std::io::Write;
        let _ = writeln!(file, "[{}] {message}", timestamp());
    }
}
