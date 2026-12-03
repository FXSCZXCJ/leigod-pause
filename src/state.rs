//! 共享状态与轻量日志（文件 + 内存环形缓冲供 GUI 读取）
//!
//! 注意：窗口「隐藏」采用屏幕外 + WS_EX_TOOLWINDOW，而不是真正 SW_HIDE：
//! eframe 0.32 对隐藏窗口请求重绘会卡在 ControlFlow::Poll 上空转（单核 100%）。
//! 托盘菜单、显示窗口、系统通知仍全部走独立线程，不依赖 GUI 循环。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Mutex, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::Local;
use eframe::egui;

/// 托盘/界面展示用的监控状态
#[derive(Clone, Debug, PartialEq)]
pub enum MonitorStatus {
    /// 未运行任何游戏
    Idle,
    /// 检测到游戏运行
    InGame(String),
    /// 宽限倒计时中（游戏已退出，剩余秒数）
    Grace(u64),
    /// token 失效，暂停请求挂起中（等待新 token）
    PendingPause,
}

impl MonitorStatus {
    pub fn tooltip_text(&self) -> String {
        const APP: &str = concat!("雷神自动暂停 v", env!("CARGO_PKG_VERSION"));
        match self {
            MonitorStatus::Idle => format!("{APP}：监控中"),
            MonitorStatus::InGame(name) => format!("{APP}：检测到 {name}"),
            MonitorStatus::Grace(left) => format!("{APP}：{left} 秒后暂停"),
            MonitorStatus::PendingPause => format!("{APP}：token失效，等待更新"),
        }
    }

    pub fn gui_text(&self) -> String {
        match self {
            MonitorStatus::Idle => "监控中，未检测到游戏".into(),
            MonitorStatus::InGame(name) => format!("检测到游戏：{name}"),
            MonitorStatus::Grace(left) => format!("游戏已退出，{left} 秒后自动暂停（期间启动游戏则取消）"),
            MonitorStatus::PendingPause => "token 已失效，暂停请求挂起，更新 token 后自动执行".into(),
        }
    }

    /// 状态条紧凑文案：窄窗口下保证单行显示；完整文案见 gui_text（HTTP 接口用）
    pub fn gui_text_short(&self) -> String {
        match self {
            MonitorStatus::Idle => "监控中".into(),
            MonitorStatus::InGame(name) => format!("游戏：{name}"),
            MonitorStatus::Grace(_) => "宽限中".into(),
            MonitorStatus::PendingPause => "token 失效，挂起".into(),
        }
    }
}

pub struct AppState {
    /// 当前 account_token
    pub token: Mutex<String>,
    /// token 变更序号，GUI/HTTP/管道/CLI 更新后 +1，monitor 据此触发挂起的暂停
    pub token_version: AtomicU64,
    /// 最近一次 API 是否验证 token 有效
    pub token_valid: AtomicBool,
    /// 最近一次已知的账号暂停状态（0=加速中 1=已暂停）
    pub pause_status: Mutex<Option<i64>>,
    /// 假暂停告警：云端标记「已暂停」但采样发现时长正在消耗
    pub fake_pause: AtomicBool,
    /// 最近一次同步的剩余时长（秒，-1=未知）。同步点：查询/暂停/恢复/游戏状态变化
    pub remaining_secs: AtomicI64,
    /// remaining_secs 的采样时刻（UNIX 秒）；GUI 在「加速中」按它本地秒级递减
    pub remaining_at: AtomicU64,
    /// 主窗口上次的位置（物理像素）；显示窗口时恢复，拖动停稳后落盘 window_pos.txt
    pub window_pos: Mutex<Option<(i32, i32)>>,
    /// 监控状态机当前状态
    pub monitor: Mutex<MonitorStatus>,
    /// 宽限期剩余秒（GUI 倒计时显示用）
    pub grace_remaining: AtomicU64,
    /// token 失效期间挂起的暂停请求
    pub pending_pause: AtomicBool,
    /// 挂起原因（展示用）
    pub pending_reason: Mutex<String>,
    /// 最近一次短信登录的 smscode_key
    pub smscode_key: Mutex<String>,
    /// smscode_key 过期时间（展示用）
    pub sms_expiry: Mutex<String>,
    /// 系统通知发送端（notify 线程持有接收端，弹 Windows toast）
    pub notify_tx: Mutex<Option<Sender<(String, String)>>>,
    /// 最近一次 API 调用结果描述（GUI 状态页展示）
    pub last_api_result: Mutex<String>,
    /// 配置文件路径
    pub config_path: PathBuf,
    /// 内存日志缓冲
    pub log_buf: Mutex<VecDeque<String>>,
    /// egui 上下文（GUI 初始化后设置；跨线程调用 send_viewport_cmd 安全）
    pub gui_ctx: Mutex<Option<egui::Context>>,
    /// 原生窗口句柄（ShowWindow 兜底用）
    pub native_hwnd: Mutex<Option<isize>>,
    /// 主窗口当前是否可见（隐藏时不跑界面布局/绘制，规避 winit 对隐藏窗口的持续重绘）
    pub gui_visible: AtomicBool,
}

impl AppState {
    pub fn new(config_path: PathBuf, token: String, smscode_key: String) -> Self {
        Self {
            token: Mutex::new(token),
            token_version: AtomicU64::new(0),
            token_valid: AtomicBool::new(false),
            pause_status: Mutex::new(None),
            fake_pause: AtomicBool::new(false),
            remaining_secs: AtomicI64::new(-1),
            remaining_at: AtomicU64::new(0),
            window_pos: Mutex::new(None),
            monitor: Mutex::new(MonitorStatus::Idle),
            grace_remaining: AtomicU64::new(0),
            pending_pause: AtomicBool::new(false),
            pending_reason: Mutex::new(String::new()),
            smscode_key: Mutex::new(smscode_key),
            sms_expiry: Mutex::new(String::new()),
            notify_tx: Mutex::new(None),
            last_api_result: Mutex::new("尚未调用过 API".into()),
            config_path,
            log_buf: Mutex::new(VecDeque::with_capacity(600)),
            gui_ctx: Mutex::new(None),
            native_hwnd: Mutex::new(None),
            gui_visible: AtomicBool::new(false),
        }
    }

    pub fn token(&self) -> String {
        self.token.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// 写入新 token 并递增版本号
    pub fn set_token(&self, token: String) {
        *self.token.lock().unwrap_or_else(|e| e.into_inner()) = token;
        self.token_version.fetch_add(1, Ordering::SeqCst);
        self.token_valid.store(true, Ordering::SeqCst);
    }

    pub fn smscode_key(&self) -> String {
        self.smscode_key.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// GUI 初始化后注入显示能力
    pub fn set_gui_handles(&self, ctx: egui::Context, native_hwnd: Option<isize>) {
        *self.gui_ctx.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx);
        *self.native_hwnd.lock().unwrap_or_else(|e| e.into_inner()) = native_hwnd;
    }

    /// 显示主窗口：原生 ShowWindow（唤醒 egui 循环）+ egui Focus 命令
    pub fn native_show_window(&self) {
        self.gui_visible.store(true, Ordering::SeqCst);
        if let Some(ctx) = self.gui_ctx.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            ctx.request_repaint();
        }
        if let Some(h) = *self.native_hwnd.lock().unwrap_or_else(|e| e.into_inner()) {
            use windows::Win32::Foundation::HWND;
            use windows::Win32::UI::WindowsAndMessaging::{
                SetForegroundWindow, ShowWindow, SW_SHOW,
            };
            let hwnd = HWND(h as *mut std::ffi::c_void);
            unsafe {
                // 恢复任务栏/Alt-Tab 入口
                set_tool_window(hwnd, false);
                // 隐藏启动的窗口停在屏幕外（规避 eframe 首帧闪现），显示前移回上次位置
                let saved = *self.window_pos.lock().unwrap_or_else(|e| e.into_inner());
                match saved.filter(|p| pos_on_screen(*p)) {
                    Some(p) => move_window_to(h, p),
                    None => center_window(h),
                }
                let _ = ShowWindow(hwnd, SW_SHOW);
                let _ = SetForegroundWindow(hwnd);
            }
        }
        log(self, "显示主窗口");
    }

    /// 隐藏主窗口：移到屏幕外但保持「可见」。
    /// 真正 ShowWindow(SW_HIDE) 后，winit 的 request_redraw 收不到 RedrawRequested，
    /// eframe 的控制流会卡在 Poll 上空转（实测点 X 隐藏后单核 ~95%）；
    /// 窗口留在屏幕外则重绘照常投递，1 秒一次的空帧开销可以忽略。
    pub fn native_hide_window(&self) {
        self.gui_visible.store(false, Ordering::SeqCst);
        if let Some(h) = *self.native_hwnd.lock().unwrap_or_else(|e| e.into_inner()) {
            use windows::Win32::Foundation::HWND;
            use windows::Win32::UI::WindowsAndMessaging::{
                SetWindowPos, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER,
            };
            unsafe {
                // 移出任务栏与 Alt-Tab，避免屏幕外的「可见」窗口留下入口
                set_tool_window(HWND(h as *mut std::ffi::c_void), true);
                let _ = SetWindowPos(
                    HWND(h as *mut std::ffi::c_void),
                    None,
                    -32000,
                    -32000,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
    }

    /// 弹出系统通知（由 notify 线程实际执行，任何线程可调用）
    pub fn push_notify(&self, title: &str, body: &str) {
        if let Some(tx) = self.notify_tx.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            let _ = tx.send((title.to_string(), body.to_string()));
        }
    }

    pub fn set_api_result(&self, text: &str) {
        *self.last_api_result.lock().unwrap_or_else(|e| e.into_inner()) = text.to_string();
    }

    /// 同步剩余时长（在每次成功查询时调用）
    pub fn sync_remaining(&self, secs: i64) {
        self.remaining_secs.store(secs, Ordering::SeqCst);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.remaining_at.store(now, Ordering::SeqCst);
    }

    /// 计算当前应显示的剩余时长：加速中按采样时刻本地递减，暂停中时长不走表、原值显示
    pub fn remaining_display(&self, billing: bool) -> Option<i64> {
        let secs = self.remaining_secs.load(Ordering::SeqCst);
        if secs < 0 {
            return None;
        }
        if !billing {
            return Some(secs);
        }
        let at = self.remaining_at.load(Ordering::SeqCst);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(at);
        Some((secs - (now.saturating_sub(at)) as i64).max(0))
    }
}

/// 剩余时长显示格式：18时50分57秒
pub fn fmt_hms(total_secs: i64) -> String {
    let t = total_secs.max(0);
    format!("{:02}时{:02}分{:02}秒", t / 3600, (t % 3600) / 60, t % 60)
}

/// 主窗口位置记忆的落盘文件（exe 同目录）
fn window_pos_file(config_path: &Path) -> PathBuf {
    config_path.with_file_name("window_pos.txt")
}

/// 位置是否大致落在主屏可见范围内（过滤屏幕外的隐藏位置与多屏拖出的离谱值）
pub fn pos_on_screen(pos: (i32, i32)) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN,
    };
    unsafe {
        let (sw, sh) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
        pos.0 >= -50 && pos.1 >= -50 && pos.0 < sw - 100 && pos.1 < sh - 100
    }
}

/// 把原生窗口移到指定物理像素位置（不改大小与 Z 序）
pub fn move_window_to(hwnd_isize: isize, pos: (i32, i32)) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        SetWindowPos, HWND_TOP, SWP_NOSIZE, SWP_NOZORDER,
    };
    unsafe {
        let _ = SetWindowPos(
            HWND(hwnd_isize as *mut std::ffi::c_void),
            HWND_TOP,
            pos.0,
            pos.1,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER,
        );
    }
}

/// 切换 WS_EX_TOOLWINDOW：隐藏时把窗口从任务栏/Alt-Tab 摘掉，显示时恢复
fn set_tool_window(hwnd: windows::Win32::Foundation::HWND, on: bool) {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, SetWindowLongPtrW, GWL_EXSTYLE, SWP_FRAMECHANGED, SWP_NOACTIVATE,
        SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, WS_EX_TOOLWINDOW,
    };
    unsafe {
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let bit = WS_EX_TOOLWINDOW.0 as isize;
        let next = if on { ex | bit } else { ex & !bit };
        if next != ex {
            let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next);
            let _ = windows::Win32::UI::WindowsAndMessaging::SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }
}

/// 把窗口移到主屏中央（无记忆位置时的兜底）
pub fn center_window(hwnd_isize: isize) {
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, GetWindowRect, SM_CXSCREEN, SM_CYSCREEN,
    };
    let hwnd = HWND(hwnd_isize as *mut std::ffi::c_void);
    unsafe {
        let sw = GetSystemMetrics(SM_CXSCREEN);
        let sh = GetSystemMetrics(SM_CYSCREEN);
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_ok() {
            let w = (rect.right - rect.left).max(0);
            let h = (rect.bottom - rect.top).max(0);
            move_window_to(hwnd_isize, (((sw - w) / 2).max(0), ((sh - h) / 2).max(0)));
        }
    }
}

/// 读取/写入记忆的窗口位置（"x,y" 物理像素）
pub fn load_window_pos_file(config_path: &Path) -> Option<(i32, i32)> {
    let text = std::fs::read_to_string(window_pos_file(config_path)).ok()?;
    let (x, y) = text.trim().split_once(',')?;
    Some((x.trim().parse().ok()?, y.trim().parse().ok()?))
}

pub fn save_window_pos_file(config_path: &Path, pos: (i32, i32)) {
    let _ = std::fs::write(window_pos_file(config_path), format!("{},{}", pos.0, pos.1));
}

#[cfg(test)]
mod tests {
    use super::fmt_hms;

    #[test]
    fn fmt_hms_matches_client_style() {
        assert_eq!(fmt_hms(0), "00时00分00秒");
        assert_eq!(fmt_hms(18 * 3600 + 50 * 60 + 57), "18时50分57秒");
        assert_eq!(fmt_hms(-5), "00时00分00秒");
        assert_eq!(fmt_hms(3661), "01时01分01秒");
    }
}

/// 追加一行日志：写入 exe 同目录 leigod_rs.log + 内存缓冲
pub fn log(state: &AppState, msg: &str) {
    let line = format!("[{}] {}", Local::now().format("%Y-%m-%d %H:%M:%S"), msg);
    // GUI 子系统下可能没有控制台，写 stdout 失败属正常，不能让它 panic
    {
        use std::io::Write;
        let _ = writeln!(std::io::stdout(), "{}", line);
    }
    let mut buf = state.log_buf.lock().unwrap_or_else(|e| e.into_inner());
    if buf.len() >= 500 {
        buf.pop_front();
    }
    buf.push_back(line.clone());
    drop(buf);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path(state))
    {
        use std::io::Write;
        let _ = writeln!(f, "{}", line);
    }
}

fn log_path(state: &AppState) -> PathBuf {
    state.config_path.with_file_name("leigod_rs.log")
}

/// 持有配置的全局句柄（各线程共享读写）
pub type SharedConfig = RwLock<crate::config::Config>;
