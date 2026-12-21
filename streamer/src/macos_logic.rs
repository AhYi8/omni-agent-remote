//! macOS 推流端纯决策逻辑（平台无关模块，便于在 Windows/CI 上跑单测）。
//!
//! 只做判定与决策，不触碰任何系统 API；`macos.rs` 按结论执行降帧与重建。

use std::time::Duration;

/// 静止节能窗口：无键鼠输入且无画面变化持续超过该时长即降帧（对齐 Windows `session.rs` 的 1.5s）。
pub const IDLE_WINDOW: Duration = Duration::from_millis(1500);

/// 节能状态下的目标帧率（对齐 Windows 端 2fps）。
pub const IDLE_FPS: u32 = 2;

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
}
