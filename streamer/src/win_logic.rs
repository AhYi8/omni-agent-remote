//! Windows 推流端纯决策逻辑（平台无关模块，便于在任意 OS 上跑单测，
//! 对齐 macOS 端 `macos_logic.rs` 的成功模式）。
//!
//! 只做判定与决策，不触碰任何系统 API；`session.rs` 按结论执行唤醒、
//! 退避重建、日志降频与 DataChannel 通知，系统调用封装在 `win_display.rs`。

#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

use std::time::Duration;

/// 启动时若显示器睡眠/黑屏导致采集构建失败，最多等待重试的总时长
/// （低于客户端 15 秒启动超时，确保能返回大白话错误而不是被强杀）。
pub const STARTUP_DISPLAY_WAIT: Duration = Duration::from_secs(10);

/// 启动等待期间轮询重试的间隔。
pub const STARTUP_POLL: Duration = Duration::from_millis(300);

/// 启动等待期间重复触发唤醒脉冲的最小间隔。
pub const STARTUP_WAKE_INTERVAL: Duration = Duration::from_secs(3);

/// 推流中显示器睡眠时重复触发唤醒的最小间隔。
pub const REBUILD_WAKE_INTERVAL: Duration = Duration::from_secs(10);

/// 推流中重建连续失败的日志降频间隔（前 REBUILD_LOG_INITIAL_ATTEMPTS 次
/// 全量记录，之后每满该间隔汇总输出一次，避免刷屏）。
pub const REBUILD_LOG_INTERVAL: Duration = Duration::from_secs(30);

/// 推流中重建连续失败前几次全量记录日志，便于第一时间看到异常与退避。
pub const REBUILD_LOG_INITIAL_ATTEMPTS: u32 = 3;

/// 启动时唤醒显示器失败后的大白话报错文案。
pub const DISPLAY_ASLEEP_STARTUP_ERROR: &str =
    "被控电脑屏幕正在睡眠，唤醒失败，请动一下鼠标或按任意键后重连";

/// 启动时检测到锁屏/安全桌面的大白话报错文案（不发唤醒脉冲）。
pub const SECURE_DESKTOP_STARTUP_ERROR: &str =
    "被控电脑当前处于锁屏或安全桌面，暂时无法采集画面，请解锁后重连";

/// 推流中锁屏/UAC 安全桌面的通知文案（与既有文案保持一致）。
pub const SECURE_DESKTOP_NOTICE: &str =
    "画面采集受阻（可能处于锁屏 / UAC 安全桌面），解锁后自动恢复";

/// 推流中显示器睡眠持续未恢复的大白话通知文案（notice code: display_asleep）。
pub const DISPLAY_ASLEEP_NOTICE: &str =
    "被控电脑屏幕正在睡眠，正在自动唤醒，若长时间无画面请动一下鼠标或按任意键";

/// 采集受阻类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayBlockKind {
    /// 锁屏 / UAC / Winlogon 等安全桌面：只提示，不发唤醒脉冲、不重建。
    SecureDesktop,
    /// 显示器睡眠 / 无活动输出：唤醒 + 退避重建 + 日志降频闭环。
    DisplayAsleep,
    /// 瞬时无新帧（WouldBlock / TimedOut）：正常等待，无需处理。
    TransientWait,
    /// 其他不可恢复错误：保持既有重建/退出节奏。
    Fatal,
}

/// 判断报错文案是否指向「显示器睡眠 / 无活动输出」。
///
/// scrap 把 `DXGI_ERROR_ACCESS_LOST` 映射为 ConnectionReset、
/// `DXGI_ERROR_SESSION_DISCONNECTED` 映射为 ConnectionAborted（raw_os_error=None）；
/// 显示器枚举为空或 DXGI 采集器创建失败也大概率是睡眠/输出未就绪。
pub fn is_display_asleep_error_msg(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("access lost")
        || lower.contains("access_lost")
        || lower.contains("session disconnected")
        || lower.contains("session_disconnected")
        || lower.contains("no displays found")
        // Capturer::new 失败时 build_capture 记录形如
        // "capturer \\.\DISPLAY1: ..."（显示器在线性存疑时的典型形态）
        || lower.contains(r"capturer \\.\display")
}

/// 依据采集错误分类受阻类型。`secure_desktop` 由调用方通过
/// OpenInputDesktop 等系统调用判定后传入，本模块不触碰系统 API。
pub fn classify_capture_error(
    kind: std::io::ErrorKind,
    msg: &str,
    secure_desktop: bool,
) -> DisplayBlockKind {
    if secure_desktop {
        return DisplayBlockKind::SecureDesktop;
    }
    if matches!(
        kind,
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    ) {
        return DisplayBlockKind::TransientWait;
    }
    if matches!(
        kind,
        std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
    ) || is_display_asleep_error_msg(msg)
    {
        return DisplayBlockKind::DisplayAsleep;
    }
    DisplayBlockKind::Fatal
}

/// 启动阶段 build_capture 失败的分类（错误只有文案，没有 io::ErrorKind）。
pub fn classify_startup_failure(msg: &str, secure_desktop: bool) -> DisplayBlockKind {
    if secure_desktop {
        return DisplayBlockKind::SecureDesktop;
    }
    if is_display_asleep_error_msg(msg) {
        return DisplayBlockKind::DisplayAsleep;
    }
    DisplayBlockKind::Fatal
}

/// 启动阶段唤醒等待的下一步动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupDisplayAction {
    /// 调用公开唤醒 API 后休眠指定时长再重试。
    WakeAndRetry(Duration),
    /// 近期已唤醒过，直接休眠指定时长后重试。
    Retry(Duration),
    /// 达到等待上限，返回大白话错误。
    Fail,
}

/// 决策启动阶段显示器睡眠时应唤醒重试、继续等待还是报错退出。
pub fn plan_startup_display_wait(
    elapsed: Duration,
    since_last_wake: Option<Duration>,
) -> StartupDisplayAction {
    if elapsed >= STARTUP_DISPLAY_WAIT {
        return StartupDisplayAction::Fail;
    }
    let remaining = STARTUP_DISPLAY_WAIT.saturating_sub(elapsed);
    let wait = STARTUP_POLL.min(remaining);
    if since_last_wake.map_or(true, |d| d >= STARTUP_WAKE_INTERVAL) {
        StartupDisplayAction::WakeAndRetry(wait)
    } else {
        StartupDisplayAction::Retry(wait)
    }
}

/// 计算推流重建失败后的退避间隔：400ms -> 800ms -> 1.6s -> 3.2s -> 上限 5s。
pub fn rebuild_backoff(attempt: u32) -> Duration {
    let clamped = attempt.max(1);
    if clamped >= 5 {
        Duration::from_secs(5)
    } else {
        Duration::from_millis(200u64.saturating_mul(1u64 << clamped))
    }
}

/// 推流中显示器睡眠时，是否应调用唤醒（距上次唤醒满 REBUILD_WAKE_INTERVAL 才触发）。
pub fn should_wake_on_rebuild(since_last_wake: Option<Duration>) -> bool {
    since_last_wake.map_or(true, |d| d >= REBUILD_WAKE_INTERVAL)
}

/// 推流中重建失败日志降频：前几次立即打，之后按 REBUILD_LOG_INTERVAL 汇总输出。
pub fn should_log_rebuild_failure(attempt: u32, since_last_log: Option<Duration>) -> bool {
    attempt <= REBUILD_LOG_INITIAL_ATTEMPTS
        || since_last_log.map_or(true, |d| d >= REBUILD_LOG_INTERVAL)
}

/// 显示器睡眠持续未恢复时是否应发 display_asleep 通知
/// （每次睡眠事件只发一次，画面恢复后由调用方复位）。
pub fn should_send_asleep_notice(attempt: u32, already_sent: bool) -> bool {
    !already_sent && attempt >= REBUILD_LOG_INITIAL_ATTEMPTS
}

/// 将 DPI-unaware 逻辑坐标（WHEP HTTP 回退下 `agent.ps1` + 网关按未感知 DPI 的
/// 主屏尺寸换算出的 x/y）按比例映射到 Per-Monitor DPI Aware 的物理像素坐标。
/// 仅当逻辑尺寸与物理尺寸不同且均合法时缩放；键盘/文本事件原样保留。
pub fn rescale_logical_input(
    events: Vec<crate::InputEvent>,
    logical: Option<(i32, i32)>,
    physical: (i32, i32),
) -> Vec<crate::InputEvent> {
    let Some((lw, lh)) = logical else {
        return events;
    };
    let (pw, ph) = physical;
    if lw <= 1 || lh <= 1 || pw <= 1 || ph <= 1 || (lw == pw && lh == ph) {
        return events;
    }
    let scale = |v: i32, src: i32, dst: i32| -> i32 {
        let clamped = v.clamp(0, src - 1) as i64;
        let mapped = (clamped * (dst - 1) as i64 + (src - 1) as i64 / 2) / (src - 1) as i64;
        mapped.clamp(0, (dst - 1) as i64) as i32
    };
    events
        .into_iter()
        .map(|mut ev| {
            if matches!(ev.kind.as_str(), "move" | "down" | "up" | "wheel") {
                if let Some(x) = ev.x {
                    ev.x = Some(scale(x, lw, pw));
                }
                if let Some(y) = ev.y {
                    ev.y = Some(scale(y, lh, ph));
                }
            }
            ev
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;

    #[test]
    fn classify_secure_desktop_has_priority() {
        assert_eq!(
            classify_capture_error(ErrorKind::ConnectionReset, "dxgi_error_access_lost", true),
            DisplayBlockKind::SecureDesktop
        );
        assert_eq!(
            classify_startup_failure("anything", true),
            DisplayBlockKind::SecureDesktop
        );
    }

    #[test]
    fn classify_transient_wait_kinds() {
        assert_eq!(
            classify_capture_error(ErrorKind::WouldBlock, "", false),
            DisplayBlockKind::TransientWait
        );
        assert_eq!(
            classify_capture_error(ErrorKind::TimedOut, "", false),
            DisplayBlockKind::TransientWait
        );
    }

    #[test]
    fn classify_display_asleep_kinds_and_messages() {
        assert_eq!(
            classify_capture_error(ErrorKind::ConnectionReset, "", false),
            DisplayBlockKind::DisplayAsleep
        );
        assert_eq!(
            classify_capture_error(ErrorKind::ConnectionAborted, "", false),
            DisplayBlockKind::DisplayAsleep
        );
        assert_eq!(
            classify_capture_error(ErrorKind::Other, "DXGI_ERROR_ACCESS_LOST", false),
            DisplayBlockKind::DisplayAsleep
        );
        assert_eq!(
            classify_capture_error(
                ErrorKind::Other,
                r"capturer \\.\DISPLAY1: device removed",
                false
            ),
            DisplayBlockKind::DisplayAsleep
        );
        assert_eq!(
            classify_startup_failure("enumerate displays: no displays found", false),
            DisplayBlockKind::DisplayAsleep
        );
    }

    #[test]
    fn classify_fatal_for_other_errors() {
        assert_eq!(
            classify_capture_error(ErrorKind::InvalidData, "", false),
            DisplayBlockKind::Fatal
        );
        assert_eq!(
            classify_capture_error(ErrorKind::Other, "no hardware h.264 encoder", false),
            DisplayBlockKind::Fatal
        );
        assert_eq!(
            classify_startup_failure("hwram: no hardware H.264 encoder found", false),
            DisplayBlockKind::Fatal
        );
        // 锁屏优先级高于睡眠，即使报错像睡眠也判为锁屏
        assert_eq!(
            classify_capture_error(ErrorKind::ConnectionReset, "", true),
            DisplayBlockKind::SecureDesktop
        );
    }

    #[test]
    fn startup_display_wait_wakes_then_polls_then_fails_at_10s() {
        // 首次发现显示器睡眠：立刻唤醒并按轮询间隔等待
        assert_eq!(
            plan_startup_display_wait(Duration::ZERO, None),
            StartupDisplayAction::WakeAndRetry(STARTUP_POLL)
        );
        // 刚唤醒不久：仅等待不重复唤醒
        assert_eq!(
            plan_startup_display_wait(
                Duration::from_millis(600),
                Some(Duration::from_millis(600))
            ),
            StartupDisplayAction::Retry(STARTUP_POLL)
        );
        // 超过唤醒间隔：再次补发唤醒
        assert_eq!(
            plan_startup_display_wait(Duration::from_secs(3), Some(STARTUP_WAKE_INTERVAL)),
            StartupDisplayAction::WakeAndRetry(STARTUP_POLL)
        );
        // 接近 10 秒上限：收尾休眠裁剪到剩余时间，确保总等待 >= 10s
        assert_eq!(
            plan_startup_display_wait(
                Duration::from_millis(9900),
                Some(Duration::from_millis(900))
            ),
            StartupDisplayAction::Retry(Duration::from_millis(100))
        );
        // 满 10 秒：放弃并返回失败
        assert_eq!(
            plan_startup_display_wait(STARTUP_DISPLAY_WAIT, Some(Duration::from_secs(1))),
            StartupDisplayAction::Fail
        );
        assert!(STARTUP_DISPLAY_WAIT >= Duration::from_secs(10));
        assert!(STARTUP_DISPLAY_WAIT < Duration::from_secs(15));
    }

    #[test]
    fn rebuild_backoff_grows_and_caps_at_5s() {
        assert_eq!(rebuild_backoff(0), Duration::from_millis(400));
        assert_eq!(rebuild_backoff(1), Duration::from_millis(400));
        assert_eq!(rebuild_backoff(2), Duration::from_millis(800));
        assert_eq!(rebuild_backoff(3), Duration::from_millis(1600));
        assert_eq!(rebuild_backoff(4), Duration::from_millis(3200));
        assert_eq!(rebuild_backoff(5), Duration::from_secs(5));
        assert_eq!(rebuild_backoff(100), Duration::from_secs(5));
    }

    #[test]
    fn rebuild_wake_throttled_to_10s() {
        assert!(should_wake_on_rebuild(None));
        assert!(!should_wake_on_rebuild(
            Some(REBUILD_WAKE_INTERVAL - Duration::from_millis(1))
        ));
        assert!(should_wake_on_rebuild(Some(REBUILD_WAKE_INTERVAL)));
    }

    #[test]
    fn rebuild_failure_logging_throttles_after_initial_attempts() {
        assert!(should_log_rebuild_failure(1, None));
        assert!(should_log_rebuild_failure(2, Some(Duration::from_millis(400))));
        assert!(should_log_rebuild_failure(3, Some(Duration::from_millis(800))));
        // 第 4 次起在降频窗口内抑制日志
        assert!(!should_log_rebuild_failure(
            4,
            Some(REBUILD_LOG_INTERVAL - Duration::from_secs(1))
        ));
        // 达到降频间隔后允许汇总输出一次
        assert!(should_log_rebuild_failure(4, Some(REBUILD_LOG_INTERVAL)));
        assert!(should_log_rebuild_failure(20, Some(REBUILD_LOG_INTERVAL)));
    }

    #[test]
    fn asleep_notice_sent_once_after_initial_attempts() {
        assert!(!should_send_asleep_notice(1, false));
        assert!(!should_send_asleep_notice(2, false));
        assert!(should_send_asleep_notice(3, false));
        assert!(!should_send_asleep_notice(4, true));
        // 大白话文案分离：睡眠与锁屏文案各自独立且可区分
        assert!(DISPLAY_ASLEEP_NOTICE.contains("睡眠"));
        assert!(SECURE_DESKTOP_NOTICE.contains("锁屏"));
        assert!(DISPLAY_ASLEEP_STARTUP_ERROR.contains("睡眠"));
        assert!(SECURE_DESKTOP_STARTUP_ERROR.contains("解锁"));
        assert_ne!(DISPLAY_ASLEEP_STARTUP_ERROR, SECURE_DESKTOP_STARTUP_ERROR);
    }

    #[test]
    fn rescale_logical_input_maps_150pct_dpi_to_physical_pixels() {
        let evs = vec![
            crate::InputEvent {
                kind: "move".into(),
                x: Some(0),
                y: Some(0),
                button: None,
                delta_x: None,
                delta_y: None,
                key: None,
                text: None,
            },
            crate::InputEvent {
                kind: "down".into(),
                x: Some(1706),
                y: Some(1066),
                button: Some("left".into()),
                delta_x: None,
                delta_y: None,
                key: None,
                text: None,
            },
            crate::InputEvent {
                kind: "move".into(),
                x: Some(853),
                y: Some(533),
                button: None,
                delta_x: None,
                delta_y: None,
                key: None,
                text: None,
            },
            crate::InputEvent {
                kind: "key_down".into(),
                x: None,
                y: None,
                button: None,
                delta_x: None,
                delta_y: None,
                key: Some("a".into()),
                text: None,
            },
        ];
        let out = rescale_logical_input(evs, Some((1707, 1067)), (2560, 1600));
        assert_eq!((out[0].x, out[0].y), (Some(0), Some(0)));
        assert_eq!((out[1].x, out[1].y), (Some(2559), Some(1599)));
        assert_eq!((out[2].x, out[2].y), (Some(1280), Some(800)));
        assert_eq!(out[3].key.as_deref(), Some("a"));
        // 100% DPI (logical == physical) is a no-op.
        let same = rescale_logical_input(out.clone(), Some((2560, 1600)), (2560, 1600));
        assert_eq!((same[2].x, same[2].y), (Some(1280), Some(800)));
    }
}
