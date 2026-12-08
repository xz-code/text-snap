//! 老板键：一键隐藏**一个指定应用**的所有可见窗口。
//!
//! 与「隐藏所有窗口」不同，目标应用在配置里按 exe 名固定下来，所以即使它
//! 当前不在前台（甚至被别的窗口盖住）也能被找到并隐藏。text-snap 自己的
//! 托盘、设置页和读取功能全程不受影响。
//!
//! ── 行为 ────────────────────────────────────────────────────
//!
//! 按一次：枚举目标 exe 的所有可见、非最小化、有标题的顶层窗口，
//! 保存位置/最大化状态后隐藏；进入激活状态并落盘。
//! 激活期间每 500ms 扫一次目标应用，把它新弹出的窗口也一起藏起来。
//! 再按一次：只恢复本次藏起来的窗口（校验 PID + 类名），回到未激活状态。
//!
//! ── 为什么用独立 worker 线程 ────────────────────────────────
//!
//! 全局热键回调在平台事件线程上同步执行；隐藏窗口可能卡在无响应的目标上，
//! Tauri 的状态访问也不适合放在热键回调里。worker 线程负责全部隐藏/恢复
//! 动作，热键回调只发一条非阻塞消息。退出路径在主线程上只做 Win32 + 文件 IO。
//!
//! ── 关键坑 ──────────────────────────────────────────────────
//!
//! · 提权窗口：普通权限进程对管理员窗口的窗口操作会被 UIPI **静默**拦下，
//!   必须执行后复核 `IsWindowVisible` 并把失败数写进日志。
//! · 无响应窗口：`IsHungAppWindow` 预检 + 异步 API + 有界轮询。
//! · HWND 会复用：恢复前校验 `IsWindow`、PID、类名三件套。
//! · 必须在隐藏前保存 `WINDOWPLACEMENT`；`SW_HIDE` 会把 showCmd 改成 SW_HIDE。
//! · 按住热键不会重复触发（实测 WM_HOTKEY 不随键盘自动重复），只处理 Pressed 即可。
//! · 目标应用重启/换窗口：激活期间用 500ms 看门狗补齐新窗口。

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};
use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT, TRUE};
use windows_sys::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, QueryFullProcessImageNameW,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindowPlacement, GetWindowTextW, GetWindowThreadProcessId,
    IsHungAppWindow, IsIconic, IsWindow, IsWindowVisible, SetWindowPlacement, SetWindowPos,
    ShowWindowAsync, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNOACTIVATE, WINDOWPLACEMENT,
};

use crate::{current_config, log_line};

/// 系统外壳窗口，永远不藏。
const SHELL_CLASSES: [&str; 4] = [
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "Progman",
    "WorkerW",
];

/// 多个 UWP 应用共用这个宿主进程，按 exe 隐藏会一次藏掉所有 UWP 窗口。
const UWP_HOST: &str = "applicationframehost.exe";

/// 激活期间检查目标应用新窗口的间隔。
const WATCHDOG_INTERVAL: Duration = Duration::from_millis(500);

/// 每次异步隐藏/恢复后的有界轮询：10 × 5ms = 最多 50ms。
const POLL_STEPS: usize = 10;
const POLL_INTERVAL: Duration = Duration::from_millis(5);

// ───────────────────────────── 对外接口 ─────────────────────────────

pub struct BossState {
    tx: Sender<Cmd>,
    shared: Arc<Shared>,
}

impl BossState {
    /// 建好状态并启动 worker 线程。
    pub fn spawn(app: AppHandle) -> Self {
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Shared {
            active: AtomicBool::new(false),
            data: Mutex::new(BossData::default()),
        });

        let worker_app = app.clone();
        let worker_shared = shared.clone();
        let spawned = std::thread::Builder::new()
            .name("text-snap-boss".to_string())
            .spawn(move || worker_loop(worker_app, rx, worker_shared));
        if let Err(err) = spawned {
            log_line(&format!("创建老板键工作线程失败：{err}"));
        }

        Self { tx, shared }
    }

    fn is_active(&self) -> bool {
        self.shared.active.load(Ordering::SeqCst)
    }
}

/// 老板键是否处于「已隐藏」状态（配置变更时用来判断要不要先恢复旧目标）。
pub fn is_active(app: &AppHandle) -> bool {
    app.try_state::<BossState>()
        .map(|state| state.is_active())
        .unwrap_or(false)
}

/// 热键按下一类入口：向 worker 投递一次切换。
/// `WM_HOTKEY` 不会因按住而重复（实测），所以不需要按键锁存/防抖。
pub fn toggle(app: &AppHandle) {
    if let Some(state) = app.try_state::<BossState>() {
        let _ = state.tx.send(Cmd::Toggle);
    }
}

/// 请求恢复（目标/热键被改掉或清空时用）。只发消息，不阻塞调用线程。
pub fn request_restore(app: &AppHandle) {
    if let Some(state) = app.try_state::<BossState>() {
        let _ = state.tx.send(Cmd::Restore);
    }
}

/// 启动时恢复上次崩溃/强杀遗留的隐藏窗口。不碰 Tauri API。
pub fn recover_from_previous_run() {
    let windows = read_persisted();
    if windows.is_empty() {
        clear_persisted();
        return;
    }

    let (ok, failed) = restore_all(&windows, true);
    clear_persisted();
    log_line(&format!(
        "老板键：检测到上次未正常退出，已恢复 {} 个窗口（失败 {}）",
        ok, failed
    ));
}

/// 退出前恢复。只在主线程调用，只做 Win32 + 文件 IO。
pub fn restore_on_exit(app: &AppHandle) {
    let Some(state) = app.try_state::<BossState>() else {
        return;
    };
    if !state.is_active() {
        return;
    }

    let windows = match state.shared.data.try_lock() {
        Ok(data) => data.hidden.clone(),
        Err(_) => read_persisted(),
    };

    if !windows.is_empty() {
        let (ok, failed) = restore_all(&windows, false);
        log_line(&format!("老板键：退出前恢复 {} 个窗口（失败 {}）", ok, failed));
    }
    clear_persisted();
    state.shared.active.store(false, Ordering::SeqCst);
}

// ───────────────────────────── worker ─────────────────────────────

enum Cmd {
    Toggle,
    Restore,
}

struct Shared {
    active: AtomicBool,
    data: Mutex<BossData>,
}

#[derive(Default)]
struct BossData {
    hidden: Vec<HiddenWindow>,
    /// 本次激活时锁定的目标 exe。看门狗和恢复都只认它，
    /// 避免「设置里改了目标」和「worker 正在看门狗」之间互相打架。
    target: Option<String>,
}

fn worker_loop(app: AppHandle, rx: Receiver<Cmd>, shared: Arc<Shared>) {
    loop {
        // 激活期间不能无限阻塞：用 500ms 超时驱动目标应用的看门狗。
        let received = if shared.active.load(Ordering::SeqCst) {
            rx.recv_timeout(WATCHDOG_INTERVAL)
        } else {
            rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
        };

        match received {
            Ok(cmd) => {
                let Ok(mut data) = shared.data.lock() else {
                    continue;
                };
                match cmd {
                    Cmd::Toggle => {
                        if shared.active.load(Ordering::SeqCst) {
                            restore_locked(&mut data, &shared.active);
                        } else {
                            hide_locked(&app, &mut data, &shared.active);
                        }
                    }
                    Cmd::Restore => {
                        if shared.active.load(Ordering::SeqCst) {
                            restore_locked(&mut data, &shared.active);
                        }
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if let Ok(mut data) = shared.data.lock() {
                    if shared.active.load(Ordering::SeqCst) {
                        sweep_locked(&mut data);
                    }
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

fn hide_locked(app: &AppHandle, data: &mut BossData, active: &AtomicBool) {
    let cfg = current_config(app);
    let Some(raw_target) = cfg.boss_target_spec() else {
        log_line("老板键：未配置目标应用");
        return;
    };
    if cfg.boss_spec().is_none() {
        log_line("老板键：未配置热键");
        return;
    }

    let target = match normalize_target(raw_target) {
        Ok(Some(target)) => target,
        Ok(None) => return,
        Err(err) => {
            log_line(&format!("老板键：目标应用无效：{err}"));
            return;
        }
    };

    let candidates = collect_target_windows(&target);
    if candidates.is_empty() {
        log_line(&format!(
            "老板键：未检测到 {} 的可见窗口（未运行或已全部最小化）",
            target
        ));
        return;
    }

    // 崩溃安全屏障：动手前先把候选窗口（含隐藏前的位置快照）落盘。
    // 恢复时会跳过仍然可见的窗口，所以把异步隐藏稍慢的窗口也留在清单里是安全的。
    let planned: Vec<HiddenWindow> = candidates.iter().map(Candidate::to_hidden).collect();
    persist(&planned);

    let mut failed = 0usize;
    for candidate in &candidates {
        if !hide_window(candidate.hwnd) {
            failed += 1;
        }
    }

    let count = candidates.len();
    data.hidden = planned;
    data.target = Some(target.clone());
    active.store(true, Ordering::SeqCst);
    log_line(&format!(
        "老板键：已隐藏 {} 的 {} 个窗口（失败 {}，可能是管理员权限或无响应窗口）",
        target, count, failed
    ));
}

fn restore_locked(data: &mut BossData, active: &AtomicBool) {
    let hidden = std::mem::take(&mut data.hidden);
    let target = data
        .target
        .take()
        .unwrap_or_else(|| "目标应用".to_string());

    let (ok, failed) = restore_all(&hidden, true);
    clear_persisted();
    active.store(false, Ordering::SeqCst);
    log_line(&format!(
        "老板键：已恢复 {} 的 {} 个窗口（失败 {}）",
        target, ok, failed
    ));
}

/// 激活期间的新窗口看门狗：只扫目标 exe，新出现的窗口自动藏起来。
fn sweep_locked(data: &mut BossData) {
    let Some(target) = data.target.clone() else {
        return;
    };

    let candidates = collect_target_windows(&target);
    if candidates.is_empty() {
        return;
    }

    let mut changed = false;
    for candidate in &candidates {
        let hwnd = candidate.hwnd as usize as u64;
        match data
            .hidden
            .iter()
            .position(|window| window.hwnd == hwnd)
        {
            Some(pos) => {
                // HWND 被复用成了别的窗口：更新记录，避免恢复时跳过。
                if data.hidden[pos].pid != candidate.pid
                    || !data.hidden[pos]
                        .class_name
                        .eq_ignore_ascii_case(&candidate.class_name)
                {
                    data.hidden[pos] = candidate.to_hidden();
                    changed = true;
                }
            }
            None => {
                data.hidden.push(candidate.to_hidden());
                changed = true;
            }
        }

        // 已在清单里的窗口也要再藏一次：用户可能在激活期间手动把它打开了。
        hide_window(candidate.hwnd);
    }

    if changed {
        persist(&data.hidden);
        log_line(&format!("老板键：{} 新出现/重新打开的窗口已一并隐藏", target));
    }
}

// ─────────────────────── 窗口枚举 ───────────────────────

struct Candidate {
    hwnd: HWND,
    pid: u32,
    class_name: String,
    placement: Placement,
}

impl Candidate {
    fn to_hidden(&self) -> HiddenWindow {
        HiddenWindow {
            hwnd: self.hwnd as usize as u64,
            pid: self.pid,
            class_name: self.class_name.clone(),
            placement: self.placement.clone(),
        }
    }
}

fn collect_target_windows(target: &str) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = Vec::new();
    let mut scan = TargetScan {
        target,
        out: &mut out,
    };
    unsafe {
        let _ = EnumWindows(Some(collect_target), &mut scan as *mut _ as LPARAM);
    }
    out
}

struct TargetScan<'a> {
    target: &'a str,
    out: &'a mut Vec<Candidate>,
}

unsafe extern "system" fn collect_target(hwnd: HWND, lparam: LPARAM) -> BOOL {
    unsafe {
        let scan = &mut *(lparam as *mut TargetScan<'_>);
        let Some((pid, class_name, title)) = inspect_window(hwnd) else {
            return TRUE;
        };
        if pid == GetCurrentProcessId() {
            return TRUE;
        }

        let Some(name) = process_name(pid) else {
            return TRUE;
        };
        if !name.eq_ignore_ascii_case(scan.target) {
            return TRUE;
        }

        let _ = title; // 标题只用于可隐藏性判断
        let Some(placement) = Placement::capture(hwnd) else {
            return TRUE;
        };

        scan.out.push(Candidate {
            hwnd,
            pid,
            class_name,
            placement,
        });
    }
    TRUE
}

/// 公共的窗口可见性/标题/外壳过滤。返回 (pid, 类名, 标题)。
unsafe fn inspect_window(hwnd: HWND) -> Option<(u32, String, String)> {
    unsafe {
        let mut pid = 0u32;
        if GetWindowThreadProcessId(hwnd, &mut pid) == 0 || pid == 0 {
            return None;
        }
        if IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 || IsHungAppWindow(hwnd) != 0 {
            return None;
        }
        if is_cloaked(hwnd) {
            return None;
        }

        let class_name = window_class(hwnd);
        if is_shell_class(&class_name) {
            return None;
        }

        let title = window_title(hwnd);
        if title.is_empty() {
            return None;
        }

        Some((pid, class_name, title))
    }
}

// ─────────────────────── 运行中应用列表 ───────────────────────

#[derive(Clone, Serialize)]
pub struct RunningApp {
    pub exe: String,
    pub title: String,
    pub windows: usize,
}

/// 给设置页的应用下拉框：列出当前有可见顶层窗口的 exe（按 exe 名去重）。
pub fn list_running_apps() -> Vec<RunningApp> {
    let mut found: Vec<(String, String)> = Vec::new();
    let mut scan = AppScan { out: &mut found };
    unsafe {
        let _ = EnumWindows(Some(collect_app), &mut scan as *mut _ as LPARAM);
    }

    let mut apps: BTreeMap<String, RunningApp> = BTreeMap::new();
    for (exe, title) in found {
        let key = exe.to_ascii_lowercase();
        let entry = apps.entry(key).or_insert_with(|| RunningApp {
            exe,
            title: title.clone(),
            windows: 0,
        });
        entry.windows += 1;
        if entry.title.is_empty() && !title.is_empty() {
            entry.title = title;
        }
    }
    apps.into_values().collect()
}

struct AppScan<'a> {
    out: &'a mut Vec<(String, String)>,
}

unsafe extern "system" fn collect_app(hwnd: HWND, lparam: LPARAM) -> BOOL {
    unsafe {
        let scan = &mut *(lparam as *mut AppScan<'_>);
        let Some((pid, _class_name, title)) = inspect_window(hwnd) else {
            return TRUE;
        };
        if pid == GetCurrentProcessId() {
            return TRUE;
        }

        let Some(exe) = process_name(pid) else {
            return TRUE;
        };
        if exe == UWP_HOST {
            return TRUE;
        }

        scan.out.push((exe, title));
    }
    TRUE
}

// ─────────────────────── 目标名校验 ───────────────────────

/// 规范化用户填写的 exe 名：去空白、补 `.exe`、拒绝路径和两个特殊目标。
pub fn normalize_target(raw: &str) -> Result<Option<String>, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    if raw.contains('\\') || raw.contains('/') || raw.contains(':') {
        return Err("只填 exe 名，不要带路径".to_string());
    }

    let name = if raw.to_ascii_lowercase().ends_with(".exe") {
        raw.to_string()
    } else {
        format!("{raw}.exe")
    };
    let lower = name.to_ascii_lowercase();

    if lower == UWP_HOST {
        return Err("UWP 应用共用 ApplicationFrameHost.exe，暂不支持按 exe 选择".to_string());
    }
    if is_self_exe(&lower) {
        return Err("不能把 text-snap 自己设为老板键目标".to_string());
    }

    Ok(Some(name))
}

fn is_self_exe(lower_name: &str) -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().to_ascii_lowercase())
        })
        .as_deref()
        == Some(lower_name)
}

// ─────────────────────── Win32 辅助 ───────────────────────

fn hide_window(hwnd: HWND) -> bool {
    unsafe {
        ShowWindowAsync(hwnd, SW_HIDE);
    }

    for _ in 0..POLL_STEPS {
        if !is_visible(hwnd) {
            return true;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    !is_visible(hwnd)
}

/// 恢复一个窗口。返回 true = 已恢复或无需恢复（已关闭/已被用户打开）。
fn restore_window(window: &HiddenWindow) -> bool {
    let hwnd = window.hwnd as usize as HWND;
    unsafe {
        if IsWindow(hwnd) == 0 {
            return true;
        }

        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid != window.pid {
            return true;
        }

        let class_name = window_class(hwnd);
        if !window.class_name.is_empty()
            && !class_name.eq_ignore_ascii_case(&window.class_name)
        {
            return true;
        }

        if IsWindowVisible(hwnd) != 0 {
            return true;
        }

        if IsHungAppWindow(hwnd) == 0 {
            let placement = window.placement.to_win32();
            SetWindowPlacement(hwnd, &placement);
        }
        ShowWindowAsync(hwnd, SW_SHOWNOACTIVATE);

        for _ in 0..POLL_STEPS {
            if IsWindowVisible(hwnd) != 0 {
                return true;
            }
            std::thread::sleep(POLL_INTERVAL);
        }

        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            0,
            0,
            0,
            0,
            SWP_SHOWWINDOW | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER
                | SWP_ASYNCWINDOWPOS,
        );
        for _ in 0..POLL_STEPS {
            if IsWindowVisible(hwnd) != 0 {
                return true;
            }
            std::thread::sleep(POLL_INTERVAL);
        }
        IsWindowVisible(hwnd) != 0
    }
}

/// 退出专用：不轮询、不等待，尽快把恢复请求发出去。
fn restore_window_no_wait(window: &HiddenWindow) -> bool {
    let hwnd = window.hwnd as usize as HWND;
    unsafe {
        if IsWindow(hwnd) == 0 {
            return true;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid != window.pid {
            return true;
        }
        if IsWindowVisible(hwnd) != 0 {
            return true;
        }
        if IsHungAppWindow(hwnd) == 0 {
            let placement = window.placement.to_win32();
            SetWindowPlacement(hwnd, &placement);
        }
        ShowWindowAsync(hwnd, SW_SHOWNOACTIVATE);
    }
    true
}

fn restore_all(windows: &[HiddenWindow], verify: bool) -> (usize, usize) {
    let mut ok = 0usize;
    let mut failed = 0usize;
    for window in windows.iter().rev() {
        let restored = if verify {
            restore_window(window)
        } else {
            restore_window_no_wait(window)
        };
        if restored {
            ok += 1;
        } else {
            failed += 1;
        }
    }
    (ok, failed)
}

fn is_visible(hwnd: HWND) -> bool {
    unsafe { IsWindowVisible(hwnd) != 0 }
}

fn is_shell_class(class_name: &str) -> bool {
    SHELL_CLASSES
        .iter()
        .any(|shell| shell.eq_ignore_ascii_case(class_name))
}

fn window_class(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let len = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    if len <= 0 {
        String::new()
    } else {
        String::from_utf16_lossy(&buf[..len as usize])
    }
}

fn window_title(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let len = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    if len <= 0 {
        String::new()
    } else {
        String::from_utf16_lossy(&buf[..len as usize])
    }
}

fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    let hr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED as u32,
            &mut cloaked as *mut u32 as *mut c_void,
            std::mem::size_of::<u32>() as u32,
        )
    };
    hr >= 0 && cloaked != 0
}

fn process_name(pid: u32) -> Option<String> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }

        let mut buf = [0u16; 512];
        let mut size = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut size);
        let _ = CloseHandle(handle);
        if ok == 0 {
            return None;
        }

        let path = String::from_utf16_lossy(&buf[..size as usize]);
        Some(
            path.rsplit(['\\', '/'])
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase(),
        )
    }
}

// ─────────────────────── 持久化 ───────────────────────

#[derive(Clone, Serialize, Deserialize)]
struct HiddenWindow {
    hwnd: u64,
    pid: u32,
    class_name: String,
    placement: Placement,
}

#[derive(Clone, Serialize, Deserialize)]
struct Placement {
    flags: u32,
    show_cmd: u32,
    pt_min: [i32; 2],
    pt_max: [i32; 2],
    rc_normal: [i32; 4],
}

impl Placement {
    fn capture(hwnd: HWND) -> Option<Self> {
        let mut placement: WINDOWPLACEMENT = unsafe { std::mem::zeroed() };
        placement.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
        if unsafe { GetWindowPlacement(hwnd, &mut placement) } == 0 {
            return None;
        }

        Some(Self {
            flags: placement.flags,
            show_cmd: placement.showCmd,
            pt_min: [placement.ptMinPosition.x, placement.ptMinPosition.y],
            pt_max: [placement.ptMaxPosition.x, placement.ptMaxPosition.y],
            rc_normal: [
                placement.rcNormalPosition.left,
                placement.rcNormalPosition.top,
                placement.rcNormalPosition.right,
                placement.rcNormalPosition.bottom,
            ],
        })
    }

    fn to_win32(&self) -> WINDOWPLACEMENT {
        WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            flags: self.flags,
            showCmd: self.show_cmd,
            ptMinPosition: windows_sys::Win32::Foundation::POINT {
                x: self.pt_min[0],
                y: self.pt_min[1],
            },
            ptMaxPosition: windows_sys::Win32::Foundation::POINT {
                x: self.pt_max[0],
                y: self.pt_max[1],
            },
            rcNormalPosition: RECT {
                left: self.rc_normal[0],
                top: self.rc_normal[1],
                right: self.rc_normal[2],
                bottom: self.rc_normal[3],
            },
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Persisted {
    #[allow(dead_code)]
    #[serde(default)]
    version: u32,
    #[serde(default)]
    windows: Vec<HiddenWindow>,
}

fn state_path() -> PathBuf {
    crate::config::dir().join("boss-state.json")
}

fn persist(windows: &[HiddenWindow]) {
    let data = Persisted {
        version: 1,
        windows: windows.to_vec(),
    };
    let Ok(json) = serde_json::to_string_pretty(&data) else {
        log_line("老板键：序列化状态失败");
        return;
    };

    let dir = crate::config::dir();
    let _ = std::fs::create_dir_all(&dir);
    let tmp = dir.join("boss-state.json.tmp");
    if let Err(err) = std::fs::write(&tmp, json) {
        log_line(&format!("老板键：写状态文件失败：{err}"));
        return;
    }
    if let Err(err) = std::fs::rename(&tmp, state_path()) {
        log_line(&format!("老板键：提交状态文件失败：{err}"));
    }
}

fn read_persisted() -> Vec<HiddenWindow> {
    let Ok(raw) = std::fs::read_to_string(state_path()) else {
        return Vec::new();
    };
    match serde_json::from_str::<Persisted>(&raw) {
        Ok(data) => data.windows,
        Err(err) => {
            log_line(&format!("老板键：状态文件解析失败（已忽略）：{err}"));
            Vec::new()
        }
    }
}

fn clear_persisted() {
    let _ = std::fs::remove_file(state_path());
    let _ = std::fs::remove_file(crate::config::dir().join("boss-state.json.tmp"));
}
