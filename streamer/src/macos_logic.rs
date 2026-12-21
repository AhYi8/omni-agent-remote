//! macOS 推流端纯决策逻辑（平台无关模块，便于在 Windows/CI 上跑单测）。
//!
//! 只做判定与决策，不触碰任何系统 API；`macos.rs` 按结论执行降帧与重建。

#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::time::Duration;

/// 静止节能窗口：无键鼠输入且无画面变化持续超过该时长即降帧（对齐 Windows `session.rs` 的 1.5s）。
pub const IDLE_WINDOW: Duration = Duration::from_millis(1500);

/// 节能状态下的目标帧率（对齐 Windows 端 2fps）。
pub const IDLE_FPS: u32 = 2;

/// 启动时若无活动显示器（屏幕睡眠/黑屏），最多等待重试的总时长（至少 10 秒，
/// 同时低于 agent.py 15 秒启动超时，确保能返回友好错误而不是被强杀）。
pub const STARTUP_DISPLAY_WAIT: Duration = Duration::from_secs(10);

/// 启动等待期间轮询活动显示器的间隔。
pub const STARTUP_DISPLAY_POLL_INTERVAL: Duration = Duration::from_millis(300);

/// 启动等待期间重复触发 IOKit 唤醒声明的最小间隔，避免高频打扰 powerd。
pub const STARTUP_WAKE_INTERVAL: Duration = Duration::from_secs(3);

/// 推流中显示器睡眠导致 rebuild 失败时，重复触发唤醒的最小间隔。
pub const REBUILD_WAKE_INTERVAL: Duration = Duration::from_secs(10);

/// 推流中 rebuild 连续失败的日志降频间隔（前 REBUILD_LOG_INITIAL_ATTEMPTS 次每次都打，
/// 之后每满该间隔才汇总输出一次，避免无限刷日志）。
pub const REBUILD_LOG_INTERVAL: Duration = Duration::from_secs(30);

/// 推流中 rebuild 连续失败前几次全量记录日志，便于第一时间看到异常与退避。
pub const REBUILD_LOG_INITIAL_ATTEMPTS: u32 = 3;

/// 启动时唤醒显示器失败后的大白话报错文案。
pub const DISPLAY_ASLEEP_STARTUP_ERROR: &str =
    "被控电脑屏幕正在睡眠，唤醒失败，请动一下鼠标或按任意键后重连";

/// 启动阶段未发现活动显示器时的下一步动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupDisplayAction {
    /// 先调用系统公开 API 声明用户活动唤醒显示器，再休眠指定时长后重试。
    WakeAndRetry(Duration),
    /// 近期已触发过唤醒，直接休眠指定时长后重试。
    Retry(Duration),
    /// 已达到等待上限，终止启动并返回友好错误。
    Fail,
}

/// 决策启动阶段无活动显示器时应唤醒重试、继续等待还是报错退出。
pub fn plan_startup_display_wait(
    elapsed: Duration,
    since_last_wake: Option<Duration>,
) -> StartupDisplayAction {
    if elapsed >= STARTUP_DISPLAY_WAIT {
        return StartupDisplayAction::Fail;
    }
    let remaining = STARTUP_DISPLAY_WAIT.saturating_sub(elapsed);
    let wait = STARTUP_DISPLAY_POLL_INTERVAL.min(remaining);
    if since_last_wake.map_or(true, |d| d >= STARTUP_WAKE_INTERVAL) {
        StartupDisplayAction::WakeAndRetry(wait)
    } else {
        StartupDisplayAction::Retry(wait)
    }
}

/// 判断报错是否属于「无活动显示器」（CGGetActiveDisplayList 为空或 SCShareableContent 无 SCDisplay）。
pub fn is_no_active_display_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("no active display")
        || lower.contains("no active scdisplay")
        || lower.contains("no active macos display")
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

/// 推流中 rebuild 失败时，是否应调用唤醒显示器（仅在无活动显示器且距上次唤醒满间隔时触发）。
pub fn should_wake_on_rebuild(
    no_active_displays: bool,
    since_last_wake: Option<Duration>,
) -> bool {
    no_active_displays && since_last_wake.map_or(true, |d| d >= REBUILD_WAKE_INTERVAL)
}

/// 推流中 rebuild 失败日志降频：前几次立即打，之后按 REBUILD_LOG_INTERVAL 降频汇总输出。
pub fn should_log_rebuild_failure(attempt: u32, since_last_log: Option<Duration>) -> bool {
    attempt <= REBUILD_LOG_INITIAL_ATTEMPTS
        || since_last_log.map_or(true, |d| d >= REBUILD_LOG_INTERVAL)
}

/// 是否应处于静止降帧状态。
///
/// `since_input`：距最近一次键鼠输入（远端注入）的时长；
/// `since_change`：距最近一次画面帧到达的时长——SCStream 画面静止时不再派发帧，
/// 因此「帧到达」即可视为画面变化，无需逐帧比对哈希（与 Windows 端语义等价）。
pub fn idle_throttled(
    power_save: bool,
    connected: bool,
    since_input: Duration,
    since_change: Duration,
) -> bool {
    power_save && connected && since_input >= IDLE_WINDOW && since_change >= IDLE_WINDOW
}

/// 节能状态下的实际采集/编码目标帧率；目标帧率至少为 1，防止除零。
pub fn effective_fps(target_fps: u32, throttled: bool) -> u32 {
    if throttled {
        IDLE_FPS
    } else {
        target_fps.max(1)
    }
}

/// 显示器快照：拓扑判定所需的最小字段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplaySnapshot {
    pub display_id: u32,
    pub pixel_w: i32,
    pub pixel_h: i32,
    pub is_primary: bool,
}

/// 显示器拓扑变化决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayChange {
    /// 当前显示器仍在且分辨率未变：不动现有流。
    Keep,
    /// 系统显示器列表为空（合盖/睡眠过渡态）：保留现有流等待唤醒，避免误拆正常流。
    WaitEmpty,
    /// 当前显示器还在但分辨率变了（系统切换分辨率/HiDPI 档位变化）：按新分辨率重建。
    Rebuild,
    /// 当前显示器已消失（拔掉外接屏/合盖）：切换到列表中指定索引的显示器
    /// （列表按主显示器优先排序，通常为 0）。
    SwitchTo(usize),
}

/// 依据重新枚举的显示器列表判定应对当前采集做什么。
/// `list` 传入已按主显示器优先排序的列表（与 macos.rs `list_displays()` 输出一致）。
pub fn plan_display_change(active: DisplaySnapshot, list: &[DisplaySnapshot]) -> DisplayChange {
    if list.is_empty() {
        return DisplayChange::WaitEmpty;
    }
    match list.iter().position(|d| d.display_id == active.display_id) {
        Some(idx) => {
            let cur = &list[idx];
            if cur.pixel_w == active.pixel_w && cur.pixel_h == active.pixel_h {
                DisplayChange::Keep
            } else {
                DisplayChange::Rebuild
            }
        }
        None => DisplayChange::SwitchTo(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ZERO: Duration = Duration::from_millis(0);
    const WIN: Duration = Duration::from_millis(1500);

    fn disp(id: u32, pw: i32, ph: i32, primary: bool) -> DisplaySnapshot {
        DisplaySnapshot {
            display_id: id,
            pixel_w: pw,
            pixel_h: ph,
            is_primary: primary,
        }
    }

    #[test]
    fn idle_requires_power_save_and_connection() {
        let idle_dur = Duration::from_millis(5000);
        assert!(!idle_throttled(false, true, idle_dur, idle_dur));
        assert!(!idle_throttled(true, false, idle_dur, idle_dur));
        assert!(idle_throttled(true, true, idle_dur, idle_dur));
    }

    #[test]
    fn idle_requires_both_input_and_frame_quiet_past_window() {
        // 恰好到达窗口阈值即判定为静止（与 Windows 端 >= 1500ms 一致）
        assert!(idle_throttled(true, true, WIN, WIN));
        assert!(!idle_throttled(
            true,
            true,
            WIN - Duration::from_millis(1),
            WIN
        ));
        assert!(!idle_throttled(
            true,
            true,
            WIN,
            WIN - Duration::from_millis(1)
        ));
        assert!(!idle_throttled(true, true, ZERO, ZERO));
    }

    #[test]
    fn effective_fps_throttles_to_idle_fps() {
        assert_eq!(effective_fps(60, true), IDLE_FPS);
        assert_eq!(effective_fps(60, false), 60);
        // 目标帧率下限保护
        assert_eq!(effective_fps(0, false), 1);
    }

    #[test]
    fn plan_keeps_stream_when_topology_unchanged() {
        let active = disp(1, 3024, 1890, true);
        let list = vec![disp(1, 3024, 1890, true), disp(2, 1920, 1080, false)];
        assert_eq!(plan_display_change(active, &list), DisplayChange::Keep);
    }

    #[test]
    fn plan_rebuilds_on_resolution_change() {
        let active = disp(1, 3024, 1890, true);
        // 同一块屏切了分辨率（如外接屏 HiDPI 档位变化）
        let list = vec![disp(1, 1512, 945, true)];
        assert_eq!(plan_display_change(active, &list), DisplayChange::Rebuild);
    }

    #[test]
    fn plan_switches_to_primary_sorted_first_when_active_gone() {
        let active = disp(2, 1920, 1080, false);
        // 外接屏（id=2）拔掉后列表只剩内建主屏
        let list = vec![disp(1, 3024, 1890, true)];
        assert_eq!(
            plan_display_change(active, &list),
            DisplayChange::SwitchTo(0)
        );
    }

    #[test]
    fn plan_waits_when_display_list_empty() {
        let active = disp(1, 3024, 1890, true);
        // 合盖/睡眠过渡态列表为空：保留现有流，避免误拆
        assert_eq!(plan_display_change(active, &[]), DisplayChange::WaitEmpty);
    }

    #[test]
    fn startup_display_wait_wakes_then_polls_then_fails_at_10s() {
        // 首次发现无活动显示器：立刻唤醒并按轮询间隔等待
        assert_eq!(
            plan_startup_display_wait(Duration::ZERO, None),
            StartupDisplayAction::WakeAndRetry(STARTUP_DISPLAY_POLL_INTERVAL)
        );
        // 刚唤醒不久：仅等待不重复唤醒
        assert_eq!(
            plan_startup_display_wait(
                Duration::from_millis(600),
                Some(Duration::from_millis(600))
            ),
            StartupDisplayAction::Retry(STARTUP_DISPLAY_POLL_INTERVAL)
        );
        // 超过唤醒间隔：再次补发唤醒
        assert_eq!(
            plan_startup_display_wait(Duration::from_secs(3), Some(STARTUP_WAKE_INTERVAL)),
            StartupDisplayAction::WakeAndRetry(STARTUP_DISPLAY_POLL_INTERVAL)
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
        assert!(DISPLAY_ASLEEP_STARTUP_ERROR.contains("睡眠"));
    }

    #[test]
    fn detects_no_active_display_errors() {
        assert!(is_no_active_display_error(
            "no active displays (可能处于合盖/睡眠过渡态)"
        ));
        assert!(is_no_active_display_error(
            "mac_capture_start failed: no active SCDisplay"
        ));
        assert!(is_no_active_display_error("no active macOS displays found"));
        assert!(!is_no_active_display_error(
            "VTCompressionSessionCreate failed: -12908"
        ));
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
    fn rebuild_wake_only_on_no_displays_and_throttled() {
        assert!(!should_wake_on_rebuild(false, None));
        assert!(should_wake_on_rebuild(true, None));
        assert!(!should_wake_on_rebuild(
            true,
            Some(REBUILD_WAKE_INTERVAL - Duration::from_millis(1))
        ));
        assert!(should_wake_on_rebuild(true, Some(REBUILD_WAKE_INTERVAL)));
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
}
