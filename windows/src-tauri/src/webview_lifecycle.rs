use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
#[cfg(target_os = "linux")]
use std::time::Duration;
use tauri::{AppHandle, Manager, PhysicalPosition, WebviewWindow, WebviewWindowBuilder, WindowEvent};

/// Default duration (3 minutes) before an idle, hidden WebView window is destroyed on Linux
/// to reclaim WebKitGTK process memory while keeping the Rust + `ksni` tray alive.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const DEFAULT_IDLE_DESTROY_TIMEOUT_MS: u64 = 180_000;

static PIN_POPOVER: AtomicBool = AtomicBool::new(false);
static KEEP_WEBVIEW_ALIVE: AtomicBool = AtomicBool::new(false);
static LAST_FOCUS_LOSS_MS: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdleDestroyState {
    pub visible: bool,
    pub pinned: bool,
    pub keep_alive: bool,
    pub last_hidden_ms: Option<u64>,
    pub timeout_ms: u64,
}

impl IdleDestroyState {
    pub const fn new(timeout_ms: u64, initially_visible: bool, now_ms: u64) -> Self {
        Self {
            visible: initially_visible,
            pinned: false,
            keep_alive: false,
            last_hidden_ms: if initially_visible { None } else { Some(now_ms) },
            timeout_ms,
        }
    }

    pub fn on_shown(&mut self) {
        self.visible = true;
        self.last_hidden_ms = None;
    }

    pub fn on_hidden(&mut self, now_ms: u64) {
        self.visible = false;
        self.last_hidden_ms = Some(now_ms);
    }

    #[cfg(test)]
    pub fn on_focused(&mut self, focused: bool, now_ms: u64) {
        if focused {
            self.on_shown();
        } else if !self.pinned {
            self.on_hidden(now_ms);
        }
    }

    pub fn on_destroyed(&mut self) {
        self.visible = false;
        self.last_hidden_ms = None;
    }

    pub fn set_pinned(&mut self, pinned: bool) {
        self.pinned = pinned;
    }

    pub fn set_keep_alive(&mut self, keep_alive: bool) {
        self.keep_alive = keep_alive;
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn should_destroy(&self, now_ms: u64) -> bool {
        if self.visible || self.pinned || self.keep_alive {
            return false;
        }
        let Some(hidden_at) = self.last_hidden_ms else {
            return false;
        };
        now_ms.saturating_sub(hidden_at) >= self.timeout_ms
    }
}

static IDLE_STATE: LazyLock<Mutex<IdleDestroyState>> = LazyLock::new(|| {
    Mutex::new(IdleDestroyState::new(
        DEFAULT_IDLE_DESTROY_TIMEOUT_MS,
        false,
        crate::now_epoch_ms(),
    ))
});

pub fn set_pin_popover_state(pin: bool) {
    PIN_POPOVER.store(pin, Ordering::SeqCst);
    if let Ok(mut state) = IDLE_STATE.lock() {
        state.set_pinned(pin);
    }
}

#[tauri::command]
pub fn set_keep_webview_alive(keep: bool) {
    KEEP_WEBVIEW_ALIVE.store(keep, Ordering::SeqCst);
    if let Ok(mut state) = IDLE_STATE.lock() {
        state.set_keep_alive(keep);
    }
}

pub fn mark_shown() {
    if let Ok(mut state) = IDLE_STATE.lock() {
        state.on_shown();
    }
}

pub fn mark_hidden() {
    let now_ms = crate::now_epoch_ms();
    if let Ok(mut state) = IDLE_STATE.lock() {
        state.on_hidden(now_ms);
    }
}

pub fn mark_destroyed() {
    if let Ok(mut state) = IDLE_STATE.lock() {
        state.on_destroyed();
    }
}

pub fn attach_main_window_events(window: &WebviewWindow) {
    let win_for_event = window.clone();
    window.on_window_event(move |event| match event {
        WindowEvent::Focused(true) => {
            mark_shown();
        }
        WindowEvent::Focused(false) => {
            if !PIN_POPOVER.load(Ordering::SeqCst) {
                LAST_FOCUS_LOSS_MS.store(crate::now_epoch_ms(), Ordering::SeqCst);
                let _ = win_for_event.hide();
                mark_hidden();
            }
        }
        WindowEvent::Destroyed => {
            mark_destroyed();
        }
        _ => {}
    });
}

/// Toggles the `"main"` popover window, recreating it from `tauri.conf.json` if it was
/// previously destroyed by the Linux idle watcher.
pub fn ensure_or_toggle_main_window(
    app: &AppHandle,
    anchor: Option<PhysicalPosition<f64>>,
    from_tray_click: bool,
) {
    if let Some(window) = app.get_webview_window("main") {
        let is_visible = window.is_visible().unwrap_or(false);
        if is_visible {
            let _ = window.hide();
            mark_hidden();
        } else {
            if from_tray_click {
                let elapsed = crate::now_epoch_ms()
                    .saturating_sub(LAST_FOCUS_LOSS_MS.load(Ordering::SeqCst));
                if elapsed < 280 {
                    return;
                }
            }
            crate::position_popover(&window, anchor);
            let _ = window.show();
            let _ = window.set_focus();
            mark_shown();
        }
        return;
    }

    let Some(cfg) = app.config().app.windows.first().cloned() else {
        return;
    };
    let Ok(builder) = WebviewWindowBuilder::from_config(app, &cfg) else {
        return;
    };
    let Ok(window) = builder.build() else {
        return;
    };

    #[cfg(target_os = "linux")]
    if let Some(icon) = app.default_window_icon() {
        let _ = window.set_icon(icon.clone());
    }

    attach_main_window_events(&window);
    crate::position_popover(&window, anchor);
    let _ = window.show();
    let _ = window.set_focus();
    mark_shown();
}

#[cfg(target_os = "linux")]
pub fn start_idle_watcher(app: AppHandle) {
    std::thread::Builder::new()
        .name("webview-idle-watcher".to_string())
        .spawn(move || {
            let check_interval = Duration::from_secs(10);
            loop {
                std::thread::sleep(check_interval);
                let now_ms = crate::now_epoch_ms();
                let should_destroy = {
                    let Ok(mut state) = IDLE_STATE.lock() else {
                        continue;
                    };
                    state.set_pinned(PIN_POPOVER.load(Ordering::SeqCst));
                    state.set_keep_alive(KEEP_WEBVIEW_ALIVE.load(Ordering::SeqCst));
                    state.should_destroy(now_ms)
                };
                if !should_destroy {
                    continue;
                }

                let app_handle = app.clone();
                let _ = app.run_on_main_thread(move || {
                    let Some(window) = app_handle.get_webview_window("main") else {
                        mark_destroyed();
                        return;
                    };
                    let destroy_now = {
                        let Ok(mut state) = IDLE_STATE.lock() else {
                            return;
                        };
                        if window.is_visible().unwrap_or(false) {
                            state.on_shown();
                            return;
                        }
                        state.set_pinned(PIN_POPOVER.load(Ordering::SeqCst));
                        state.set_keep_alive(KEEP_WEBVIEW_ALIVE.load(Ordering::SeqCst));
                        if state.should_destroy(crate::now_epoch_ms()) {
                            state.on_destroyed();
                            true
                        } else {
                            false
                        }
                    };
                    if destroy_now {
                        let _ = window.destroy();
                    }
                });
            }
        })
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_destroy_waits_for_full_180s_timeout() {
        let mut state = IdleDestroyState::new(DEFAULT_IDLE_DESTROY_TIMEOUT_MS, false, 1_000);
        assert!(!state.should_destroy(1_000));
        assert!(!state.should_destroy(180_999));
        assert!(state.should_destroy(181_000));

        state.on_shown();
        assert!(!state.should_destroy(500_000));

        state.on_hidden(500_000);
        assert!(!state.should_destroy(679_999));
        assert!(state.should_destroy(680_000));
    }

    #[test]
    fn idle_destroy_blocked_when_pinned_or_kept_alive() {
        let mut state = IdleDestroyState::new(DEFAULT_IDLE_DESTROY_TIMEOUT_MS, false, 10_000);

        state.set_pinned(true);
        assert!(!state.should_destroy(500_000));
        state.set_pinned(false);
        assert!(state.should_destroy(500_000));

        state.set_keep_alive(true);
        assert!(!state.should_destroy(500_000));
        state.set_keep_alive(false);
        assert!(state.should_destroy(500_000));
    }

    #[test]
    fn show_and_focus_reset_hidden_timestamp() {
        let mut state = IdleDestroyState::new(DEFAULT_IDLE_DESTROY_TIMEOUT_MS, false, 1_000);
        assert!(!state.should_destroy(100_000));

        state.on_focused(true, 100_000);
        assert!(state.visible);
        assert_eq!(state.last_hidden_ms, None);
        assert!(!state.should_destroy(500_000));

        state.on_focused(false, 500_000);
        assert!(!state.visible);
        assert_eq!(state.last_hidden_ms, Some(500_000));
        assert!(!state.should_destroy(679_999));
        assert!(state.should_destroy(680_000));
    }

    #[test]
    fn focus_loss_while_pinned_keeps_window_visible() {
        let mut state = IdleDestroyState::new(DEFAULT_IDLE_DESTROY_TIMEOUT_MS, true, 1_000);
        state.set_pinned(true);
        state.on_focused(false, 5_000);
        assert!(state.visible);
        assert_eq!(state.last_hidden_ms, None);
        assert!(!state.should_destroy(500_000));
    }

    #[test]
    fn destroyed_window_clears_pending_destroy_until_reopened() {
        let mut state = IdleDestroyState::new(DEFAULT_IDLE_DESTROY_TIMEOUT_MS, false, 1_000);
        assert!(state.should_destroy(200_000));

        state.on_destroyed();
        assert!(!state.visible);
        assert_eq!(state.last_hidden_ms, None);
        assert!(!state.should_destroy(500_000));

        state.on_shown();
        state.on_hidden(500_000);
        assert!(!state.should_destroy(679_999));
        assert!(state.should_destroy(680_000));
    }
}
