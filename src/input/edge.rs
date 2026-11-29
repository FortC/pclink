//! Screen-Edge Dwell Quick Switcher
//!
//! Monitors cursor position at a lightweight 30Hz (zero mouse hook overhead!).
//! When the cursor dwells at any configured outer screen edge (Top / Bottom / Left / Right)
//! for `dwell_secs` (default 3.0s), displays a sleek live countdown progress bar OSD and
//! seamlessly switches active control to the other device.
//!
//! Multi-monitor aware: checks whether an adjacent monitor exists past the touched edge so
//! moving between two Desktop monitors NEVER causes accidental switches!

use crate::config::EdgeSwitchConfig;
use crate::state::{AppState, OsdNotification};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScreenEdge {
    Top,
    Bottom,
    Left,
    Right,
}

impl ScreenEdge {
    fn label(&self) -> &'static str {
        match self {
            ScreenEdge::Top => "顶部边缘",
            ScreenEdge::Bottom => "底部边缘",
            ScreenEdge::Left => "左侧边缘",
            ScreenEdge::Right => "右侧边缘",
        }
    }
}

pub fn start_edge_switch_monitor(state: Arc<AppState>) {
    #[cfg(windows)]
    {
        thread::Builder::new()
            .name("pclink-edge-dwell".into())
            .spawn(move || run_edge_loop(state))
            .expect("spawn edge dwell thread");
    }
}

#[cfg(windows)]
fn detect_touched_outer_edge(cfg: &EdgeSwitchConfig) -> Option<ScreenEdge> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
        MONITOR_DEFAULTTONULL,
    };
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

    unsafe {
        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_err() {
            return None;
        }
        let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        if hmon.is_invalid() {
            return None;
        }
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(hmon, &mut mi).as_bool() {
            return None;
        }

        let r = mi.rcMonitor;
        let margin = 2;

        // Check each enabled edge AND confirm no adjacent monitor lies immediately beyond it!
        if cfg.bottom && pt.y >= r.bottom - 1 - margin {
            let beyond = POINT {
                x: pt.x,
                y: r.bottom + 8,
            };
            if MonitorFromPoint(beyond, MONITOR_DEFAULTTONULL).is_invalid() {
                return Some(ScreenEdge::Bottom);
            }
        }
        if cfg.top && pt.y <= r.top + margin {
            let beyond = POINT {
                x: pt.x,
                y: r.top - 8,
            };
            if MonitorFromPoint(beyond, MONITOR_DEFAULTTONULL).is_invalid() {
                return Some(ScreenEdge::Top);
            }
        }
        if cfg.left && pt.x <= r.left + margin {
            let beyond = POINT {
                x: r.left - 8,
                y: pt.y,
            };
            if MonitorFromPoint(beyond, MONITOR_DEFAULTTONULL).is_invalid() {
                return Some(ScreenEdge::Left);
            }
        }
        if cfg.right && pt.x >= r.right - 1 - margin {
            let beyond = POINT {
                x: r.right + 8,
                y: pt.y,
            };
            if MonitorFromPoint(beyond, MONITOR_DEFAULTTONULL).is_invalid() {
                return Some(ScreenEdge::Right);
            }
        }

        None
    }
}

#[cfg(windows)]
fn run_edge_loop(state: Arc<AppState>) {
    let mut current_edge: Option<ScreenEdge> = None;
    let mut dwell_start = Instant::now();
    let mut showing_progress = false;
    let mut must_leave_edge = false;

    loop {
        // Adaptive sleep: 25ms while animating edge countdown, 60ms watching edges, 250ms when idle!
        let sleep_ms = if showing_progress || current_edge.is_some() {
            28
        } else if state.active_target_id.load(Ordering::Relaxed) == state.local_device_id()
            && !state.paused.load(Ordering::Relaxed)
            && !state.peers.read().is_empty()
            && state.config.read().edge_switch.any_edge_enabled()
        {
            60
        } else {
            250
        };
        thread::sleep(Duration::from_millis(sleep_ms));

        let local_id = state.local_device_id();
        let is_local_active = state.active_target_id.load(Ordering::Relaxed) == local_id;
        let paused = state.paused.load(Ordering::Relaxed);
        let cfg = state.config.read().edge_switch.clone();

        if !is_local_active || paused || !cfg.any_edge_enabled() {
            if showing_progress {
                state.cancel_osd_progress();
                showing_progress = false;
            }
            current_edge = None;
            must_leave_edge = false;
            continue;
        }

        // Cooldown right after a switch so incoming cursor never immediately ping-pongs
        if state.last_switch_at.read().elapsed() < Duration::from_millis(1200) {
            if showing_progress {
                state.cancel_osd_progress();
                showing_progress = false;
            }
            current_edge = None;
            continue;
        }

        let Some((next_slot, next_name, next_id)) = state.next_toggle_target() else {
            if showing_progress {
                state.cancel_osd_progress();
                showing_progress = false;
            }
            current_edge = None;
            continue;
        };

        // Do not trigger edge dwell toward a peer that has paused sharing
        let next_paused = state
            .peers
            .read()
            .get(&next_id)
            .map(|p| p.remote_paused)
            .unwrap_or(false);
        if next_paused {
            if showing_progress {
                state.cancel_osd_progress();
                showing_progress = false;
            }
            current_edge = None;
            continue;
        }

        let touched = detect_touched_outer_edge(&cfg);

        // If we just triggered a switch previously, require leaving the edge zone once
        if must_leave_edge {
            if touched.is_none() {
                must_leave_edge = false;
            }
            continue;
        }

        match (current_edge, touched) {
            (_, None) => {
                if showing_progress {
                    state.cancel_osd_progress();
                    showing_progress = false;
                }
                current_edge = None;
            }
            (Some(prev), Some(now_edge)) if prev == now_edge => {
                let elapsed = dwell_start.elapsed().as_secs_f32();
                let target_secs = cfg.dwell_secs.clamp(0.3, 10.0);

                if elapsed >= target_secs {
                    // Dwell completed -> switch device immediately!
                    showing_progress = false;
                    current_edge = None;
                    must_leave_edge = true;
                    state.toggle_next_device();
                } else {
                    // Silent grace window (0.28s) avoids flashing OSD during quick edge clicks
                    let grace = (target_secs * 0.15).min(0.28);
                    if elapsed >= grace {
                        let progress = ((elapsed - grace) / (target_secs - grace).max(0.05))
                            .clamp(0.0, 1.0);
                        let remain = (target_secs - elapsed).max(0.1);
                        state.push_osd(OsdNotification {
                            slot: next_slot,
                            target_name: format!("即将切换 → {}", next_name),
                            is_local: false,
                            subtitle: format!(
                                "{}停留 {:.1}s 后切换（移开鼠标取消）",
                                now_edge.label(),
                                remain
                            ),
                            progress: Some(progress),
                        });
                        showing_progress = true;
                    }
                }
            }
            (_, Some(new_edge)) => {
                if showing_progress {
                    state.cancel_osd_progress();
                    showing_progress = false;
                }
                current_edge = Some(new_edge);
                dwell_start = Instant::now();
            }
        }
    }
}
