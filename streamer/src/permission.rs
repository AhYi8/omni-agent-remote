//! Server-side watch/control permission for one streaming session.
//!
//! The gateway issues a capability (the ceiling) and a current mode.
//! Both reach the streamer only through trusted paths: launch args
//! from the agent, or the agent's stdin control channel. The browser
//! DataChannel can never raise its own permission; in watch mode the
//! P2P loop drops every mutating message before it reaches input,
//! clipboard, file or system-action handling.
//!
//! Platform-neutral so the decision logic is unit-tested on any OS.

use std::sync::{Arc, RwLock};

use crate::InputEvent;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Control,
    Watch,
}

impl Mode {
    pub fn parse(value: Option<&str>) -> Option<Mode> {
        match value.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("control") => Some(Mode::Control),
            Some("watch") => Some(Mode::Watch),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Control => "control",
            Mode::Watch => "watch",
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Inner {
    capability: Mode,
    mode: Mode,
}

/// Shared between the session loop (stdin commands update it) and the
/// P2P thread (DataChannel messages are checked against it).
#[derive(Debug, Clone)]
pub struct Permission {
    inner: Arc<RwLock<Inner>>,
}

impl Permission {
    pub fn new(capability: Mode, mode: Mode) -> Self {
        let mode = if capability == Mode::Watch {
            Mode::Watch
        } else {
            mode
        };
        Self {
            inner: Arc::new(RwLock::new(Inner { capability, mode })),
        }
    }

    pub fn mode(&self) -> Mode {
        self.inner.read().map(|g| g.mode).unwrap_or(Mode::Watch)
    }

    pub fn capability(&self) -> Mode {
        self.inner
            .read()
            .map(|g| g.capability)
            .unwrap_or(Mode::Watch)
    }

    pub fn allows_control(&self) -> bool {
        self.mode() == Mode::Control
    }

    /// Apply a trusted mode/capability update. A watch capability is
    /// a hard ceiling: asking for control afterwards stays in watch.
    /// Returns the effective (mode, capability).
    pub fn update(&self, capability: Option<Mode>, mode: Option<Mode>) -> (Mode, Mode) {
        let mut guard = match self.inner.write() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(cap) = capability {
            guard.capability = cap;
        }
        if let Some(m) = mode {
            guard.mode = m;
        }
        if guard.capability == Mode::Watch {
            guard.mode = Mode::Watch;
        }
        (guard.mode, guard.capability)
    }
}

impl Default for Permission {
    /// Old agents that pass no mode keep today's behavior (control);
    /// the gateway still enforces HTTP input for watch sessions.
    fn default() -> Self {
        Self::new(Mode::Control, Mode::Control)
    }
}

/// Filter input events for the current mode. Control passes through.
/// Watch keeps only safety releases (key_up / mouse up) so switching
/// modes can never leave a key or button stuck down, and strips the
/// coordinates from mouse-up so a release cannot move the cursor.
pub fn filter_input_events(events: Vec<InputEvent>, mode: Mode) -> Vec<InputEvent> {
    if mode == Mode::Control {
        return events;
    }
    events
        .into_iter()
        .filter(|ev| ev.kind == "key_up" || ev.kind == "up")
        .map(|mut ev| {
            ev.x = None;
            ev.y = None;
            ev.delta_x = None;
            ev.delta_y = None;
            ev.text = None;
            ev
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(kind: &str) -> InputEvent {
        InputEvent {
            kind: kind.to_string(),
            x: Some(10),
            y: Some(20),
            button: Some("left".to_string()),
            delta_x: None,
            delta_y: None,
            key: Some("a".to_string()),
            text: None,
        }
    }

    #[test]
    fn watch_capability_is_a_ceiling() {
        let p = Permission::new(Mode::Watch, Mode::Control);
        assert_eq!(p.mode(), Mode::Watch);
        let (mode, cap) = p.update(None, Some(Mode::Control));
        assert_eq!(mode, Mode::Watch);
        assert_eq!(cap, Mode::Watch);
        assert!(!p.allows_control());
    }

    #[test]
    fn control_capability_switches_both_ways() {
        let p = Permission::new(Mode::Control, Mode::Watch);
        assert_eq!(p.mode(), Mode::Watch);
        assert_eq!(p.update(None, Some(Mode::Control)).0, Mode::Control);
        assert!(p.allows_control());
        assert_eq!(p.update(None, Some(Mode::Watch)).0, Mode::Watch);
    }

    #[test]
    fn downgrading_capability_forces_watch() {
        let p = Permission::default();
        let (mode, cap) = p.update(Some(Mode::Watch), Some(Mode::Control));
        assert_eq!((mode, cap), (Mode::Watch, Mode::Watch));
    }

    #[test]
    fn watch_filter_keeps_only_releases_without_coords() {
        let out = filter_input_events(
            vec![
                ev("move"),
                ev("down"),
                ev("up"),
                ev("key_down"),
                ev("key_up"),
                ev("text"),
                ev("wheel"),
            ],
            Mode::Watch,
        );
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].kind, "up");
        assert_eq!(out[0].x, None);
        assert_eq!(out[0].y, None);
        assert_eq!(out[1].kind, "key_up");
    }

    #[test]
    fn control_filter_passes_everything() {
        let out = filter_input_events(vec![ev("down"), ev("text")], Mode::Control);
        assert_eq!(out.len(), 2);
    }
}
