use crate::clipboard;
use crate::config::{
    EdgeSwitchConfig, HotkeyConfig, HotkeySpec, MouseSwitchButton, MouseTransportMode, OsdCorner,
};
use crate::network::NetworkEngine;
use crate::state::{AppState, OsdNotification, TransferKind};
use crate::stream::StreamEngine;
use crate::sysutil;
use crate::transfer::{self, BulkJob, TransferEngine};
use crate::tray::TrayCommand;
use crate::updater::{UpdateEngine, UpdateStatus, UPDATE_APP_NAME, UPDATE_PLATFORM, UPDATE_SERVER_BASE_URL};
use crossbeam_channel::Receiver;
use eframe::egui::{
    self, Align2, Color32, FontData, FontDefinitions, FontFamily, FontId, Pos2, Rect, RichText,
    Rounding, Sense, Stroke, Vec2,
};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

// ============================================================================
// Design System Tokens — Restrained Obsidian-Graphite Native Utility Palette
// ============================================================================
const BG_CANVAS: Color32 = Color32::from_rgb(13, 14, 18);
const BG_SIDEBAR: Color32 = Color32::from_rgb(18, 20, 26);
const BG_SURFACE: Color32 = Color32::from_rgb(23, 25, 33);
const BG_SURFACE_ACTIVE: Color32 = Color32::from_rgb(27, 32, 44);
const BG_RECESSED: Color32 = Color32::from_rgb(15, 17, 22);
const BG_HOVER: Color32 = Color32::from_rgb(31, 35, 46);
const BG_STATUSBAR: Color32 = Color32::from_rgb(15, 16, 21);

const BORDER_SUBTLE: Color32 = Color32::from_rgb(35, 38, 48);
const BORDER_DIVIDER: Color32 = Color32::from_rgb(30, 33, 42);
const BORDER_STRONG: Color32 = Color32::from_rgb(54, 60, 74);

const TEXT_PRIMARY: Color32 = Color32::from_rgb(236, 238, 242);
const TEXT_SECONDARY: Color32 = Color32::from_rgb(144, 151, 166);
const TEXT_MUTED: Color32 = Color32::from_rgb(98, 105, 120);

const ACCENT_BLUE: Color32 = Color32::from_rgb(74, 136, 255);
const ACCENT_GREEN: Color32 = Color32::from_rgb(38, 194, 129);
const ACCENT_AMBER: Color32 = Color32::from_rgb(229, 169, 60);
const ACCENT_RED: Color32 = Color32::from_rgb(229, 83, 83);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Dashboard,
    Stream,
    ClipboardFiles,
    Hotkeys,
    NetworkOsd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecordTarget {
    Slot(usize),
    Toggle,
}

pub struct PcLinkUi {
    state: Arc<AppState>,
    net: Arc<NetworkEngine>,
    transfer: Arc<TransferEngine>,
    stream: Arc<StreamEngine>,
    updater: Arc<UpdateEngine>,
    tray_rx: Receiver<TrayCommand>,
    tab: Tab,
    manual_ip_input: String,
    pin_draft: String,
    is_admin: bool,
    autostart_enabled: bool,
    local_ips: Vec<String>,
    last_ip_refresh: Instant,
    recording: Option<(
        RecordTarget,
        Receiver<(u16, crate::config::HotkeyModifiers)>,
    )>,
    hidden_to_tray: bool,
    /// True when launched with `--minimized` at off-screen coordinates; restored to primary
    /// monitor center the first time the user opens the window from the tray.
    started_offscreen: bool,
    /// Workaround for eframe 0.29 unconditionally calling `window.set_visible(true)` on Frame 1:
    /// explicitly enforce `ViewportCommand::Visible(false)` immediately after Frame 1 when
    /// started with `--minimized` / `start_minimized` so no blank black window ever appears!
    initial_hide_frames_left: u8,
    /// Extra rapid repaints right after first visible frame so heavy Windows logon DWM/GL init
    /// can never stall on an unpresented initial frame.
    startup_paint_frames: u8,
    /// Easy-series PL master logo texture displayed in the sidebar header.
    brand_tex: egui::TextureHandle,
}

impl PcLinkUi {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        state: Arc<AppState>,
        net: Arc<NetworkEngine>,
        transfer: Arc<TransferEngine>,
        stream: Arc<StreamEngine>,
        updater: Arc<UpdateEngine>,
        tray_rx: Receiver<TrayCommand>,
    ) -> Self {
        install_chinese_fonts(&cc.egui_ctx);
        apply_graphite_theme(&cc.egui_ctx);

        let ctx_clone = cc.egui_ctx.clone();
        state.set_ui_repaint_callback(Box::new(move || {
            ctx_clone.request_repaint();
        }));

        let (ips, _) = sysutil::local_lan_ipv4_and_broadcasts();
        let local_ips = ips.into_iter().map(|ip| ip.to_string()).collect();
        let pin_draft = state.config.read().group_code.clone();
        let autostart_enabled = sysutil::is_autostart_enabled();
        let hidden_init = !state.ui_visible.load(Ordering::Relaxed);
        let brand_img = egui::ColorImage::from_rgba_unmultiplied(
            [crate::tray::APP_ICON_SIZE, crate::tray::APP_ICON_SIZE],
            &crate::tray::app_icon_rgba_64(),
        );
        let brand_tex = cc.egui_ctx.load_texture(
            "pclink_easy_pl_brand",
            brand_img,
            egui::TextureOptions::LINEAR,
        );

        Self {
            state,
            net,
            transfer,
            stream,
            updater,
            tray_rx,
            tab: Tab::Dashboard,
            manual_ip_input: String::new(),
            pin_draft,
            is_admin: sysutil::is_elevated(),
            autostart_enabled,
            local_ips,
            last_ip_refresh: Instant::now(),
            recording: None,
            hidden_to_tray: hidden_init,
            started_offscreen: hidden_init,
            initial_hide_frames_left: if hidden_init { 2 } else { 0 },
            startup_paint_frames: 3,
            brand_tex,
        }
    }

    fn restore_from_offscreen_if_needed(&mut self, ctx: &egui::Context) {
        if self.started_offscreen {
            self.started_offscreen = false;
            let ppp = ctx.pixels_per_point().max(1.0);
            let (sw, sh) = sysutil::primary_screen_size();
            let x = ((sw as f32 / ppp - 920.0) * 0.5).max(40.0);
            let y = ((sh as f32 / ppp - 640.0) * 0.5).max(40.0);
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(Pos2::new(x, y)));
        }
    }

    fn process_tray_commands(&mut self, ctx: &egui::Context) {
        while let Ok(cmd) = self.tray_rx.try_recv() {
            match cmd {
                TrayCommand::ShowWindow => {
                    self.initial_hide_frames_left = 0;
                    self.hidden_to_tray = false;
                    self.startup_paint_frames = 3;
                    self.state.ui_visible.store(true, Ordering::Release);
                    self.restore_from_offscreen_if_needed(ctx);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    ctx.request_repaint();
                }
                TrayCommand::CheckUpdate => {
                    self.initial_hide_frames_left = 0;
                    self.hidden_to_tray = false;
                    self.startup_paint_frames = 3;
                    self.tab = Tab::NetworkOsd;
                    self.state.ui_visible.store(true, Ordering::Release);
                    self.restore_from_offscreen_if_needed(ctx);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    self.updater.check_now(true);
                    ctx.request_repaint();
                }
            }
        }
    }

    fn handle_drag_and_drop(&mut self, ctx: &egui::Context) {
        let hovered_count = ctx.input(|i| i.raw.hovered_files.len());
        let dropped_paths: Vec<std::path::PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });

        if !dropped_paths.is_empty() {
            let has_peers = !self.state.peers.read().is_empty();
            if has_peers {
                let count = dropped_paths.len();
                self.transfer.broadcast_job(BulkJob::Files(dropped_paths));
                self.state.set_status(format!("已开始发送拖入的 {} 个文件/文件夹", count));
            } else {
                self.state
                    .set_status("暂未连接局域网设备，请连接后再拖放发送文件");
            }
        }

        if hovered_count > 0 {
            let has_peers = !self.state.peers.read().is_empty();
            let screen = ctx.screen_rect();
            let painter = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::new("pclink_drop_overlay"),
            ));
            painter.rect_filled(
                screen,
                Rounding::ZERO,
                Color32::from_rgba_unmultiplied(11, 13, 18, 215),
            );
            let box_rect = screen.shrink(28.0);
            let accent = if has_peers { ACCENT_BLUE } else { ACCENT_AMBER };
            painter.rect(
                box_rect,
                Rounding::same(12.0),
                Color32::from_rgba_unmultiplied(23, 27, 37, 230),
                Stroke::new(1.8_f32, accent),
            );
            let headline = if has_peers {
                format!("松手立即发送 {} 个文件/文件夹到已连接设备", hovered_count)
            } else {
                "暂未连接局域网设备，无法发送文件".to_string()
            };
            painter.text(
                box_rect.center() - Vec2::new(0.0, 10.0),
                Align2::CENTER_CENTER,
                headline,
                FontId::proportional(16.0),
                TEXT_PRIMARY,
            );
            painter.text(
                box_rect.center() + Vec2::new(0.0, 16.0),
                Align2::CENTER_CENTER,
                if has_peers {
                    "通过独立 TCP 45681 高速侧信道直传，不影响键鼠延迟"
                } else {
                    "请先在另一台电脑运行 PCLink 或在首页输入对方 IP 直连"
                },
                FontId::proportional(12.0),
                TEXT_SECONDARY,
            );
        }
    }

    fn poll_hotkey_recording(&mut self) {
        let Some((target, rx)) = &self.recording else {
            return;
        };
        if let Ok((vk, mods)) = rx.try_recv() {
            let new_spec = HotkeySpec::new(mods, vk);
            {
                let mut cfg = self.state.config.write();
                match *target {
                    RecordTarget::Slot(idx) => cfg.hotkeys.slot_hotkeys[idx] = new_spec,
                    RecordTarget::Toggle => cfg.hotkeys.toggle_hotkey = new_spec,
                }
                let _ = cfg.save();
            }
            self.state.notify_hook_sync();
            self.state
                .set_status(format!("快捷键已更新：{}", new_spec.display_string()));
            self.recording = None;
        } else if !self.state.hotkey_recording.load(Ordering::Relaxed) {
            self.recording = None;
        }
    }
}

impl eframe::App for PcLinkUi {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [
            BG_CANVAS.r() as f32 / 255.0,
            BG_CANVAS.g() as f32 / 255.0,
            BG_CANVAS.b() as f32 / 255.0,
            1.0,
        ]
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.process_tray_commands(ctx);
        self.poll_hotkey_recording();

        // Intercept window close -> minimize to system tray if configured, otherwise clean exit
        if ctx.input(|i| i.viewport().close_requested()) {
            let close_to_tray = self.state.config.read().close_to_tray;
            if close_to_tray {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                self.initial_hide_frames_left = 0;
                self.hidden_to_tray = true;
                self.state.ui_visible.store(false, Ordering::Release);
                sysutil::trim_working_set();
                return;
            } else {
                self.state.request_clean_exit();
                return;
            }
        }

        if self.hidden_to_tray {
            if self.initial_hide_frames_left > 0 {
                // `ViewportCommand::Visible(false)` runs in `handle_viewport_output` right AFTER
                // eframe 0.29's unconditional Frame-1 `window.set_visible(true)`, guaranteeing
                // silent startup to the system tray with zero lingering black window!
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                self.initial_hide_frames_left -= 1;
                if self.initial_hide_frames_left > 0 {
                    ctx.request_repaint_after(Duration::from_millis(60));
                } else {
                    sysutil::trim_working_set();
                }
                return;
            }

            // Failsafe: if Windows somehow focused/restored our viewport while `hidden_to_tray`
            // was still true, NEVER leave the user staring at an unpainted blank window!
            let viewport_focused = ctx.input(|i| i.viewport().focused == Some(true));
            if viewport_focused {
                self.hidden_to_tray = false;
                self.startup_paint_frames = 2;
                self.state.ui_visible.store(true, Ordering::Release);
                self.restore_from_offscreen_if_needed(ctx);
            } else {
                return;
            }
        }

        if self.last_ip_refresh.elapsed() > Duration::from_secs(10) {
            let (ips, _) = sysutil::local_lan_ipv4_and_broadcasts();
            self.local_ips = ips.into_iter().map(|ip| ip.to_string()).collect();
            self.last_ip_refresh = Instant::now();
        }

        if self.startup_paint_frames > 0 {
            self.startup_paint_frames -= 1;
            ctx.request_repaint_after(Duration::from_millis(80));
        } else {
            ctx.request_repaint_after(Duration::from_millis(500));
        }

        // 1. Minimalist Bottom Status Bar
        egui::TopBottomPanel::bottom("pclink_statusbar")
            .exact_height(28.0)
            .frame(
                egui::Frame::none()
                    .fill(BG_STATUSBAR)
                    .stroke(Stroke::new(1.0_f32, BORDER_DIVIDER))
                    .inner_margin(egui::Margin::symmetric(14.0, 5.0)),
            )
            .show(ctx, |ui| {
                self.render_statusbar(ui);
            });

        // 2. Native Left Navigation Rail
        egui::SidePanel::left("pclink_sidebar")
            .exact_width(196.0)
            .resizable(false)
            .frame(
                egui::Frame::none()
                    .fill(BG_SIDEBAR)
                    .stroke(Stroke::new(1.0_f32, BORDER_DIVIDER))
                    .inner_margin(egui::Margin {
                        left: 12.0,
                        right: 12.0,
                        top: 16.0,
                        bottom: 12.0,
                    }),
            )
            .show(ctx, |ui| {
                self.render_sidebar(ui);
            });

        // 3. Main Content Canvas
        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(BG_CANVAS)
                    .inner_margin(egui::Margin {
                        left: 24.0,
                        right: 24.0,
                        top: 20.0,
                        bottom: 18.0,
                    }),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| match self.tab {
                        Tab::Dashboard => self.render_dashboard(ui),
                        Tab::Stream => self.render_stream_tab(ui),
                        Tab::ClipboardFiles => self.render_clipboard_tab(ui),
                        Tab::Hotkeys => self.render_hotkeys_tab(ui),
                        Tab::NetworkOsd => self.render_network_osd_tab(ui),
                    });
            });

        // 4. Global File/Folder Drag-and-Drop Overlay
        self.handle_drag_and_drop(ctx);
    }
}

impl PcLinkUi {
    fn render_sidebar(&mut self, ui: &mut egui::Ui) {
        let paused = self.state.paused.load(Ordering::Relaxed);
        let active = self.state.active_target.read().clone();
        let local_id = self.state.local_device_id();
        let is_local = active.device_id == local_id;
        let peer_count = self.state.peers.read().len();
        let stream_active = {
            let st = self.state.stream_status.read();
            st.hosting || st.viewing
        };
        let update_available_ver = self
            .state
            .update_status
            .read()
            .available_version()
            .map(|s| s.to_string());

        // Brand Header (Easy-series PL Logo)
        ui.horizontal(|ui| {
            ui.add(
                egui::Image::new((self.brand_tex.id(), Vec2::splat(26.0)))
                    .rounding(Rounding::same(4.0)),
            );
            ui.add_space(4.0);
            ui.vertical(|ui| {
                ui.add_space(1.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("PCLink")
                            .size(15.5)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.label(
                        RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                            .size(10.5)
                            .color(TEXT_MUTED),
                    );
                });
            });
        });

        ui.add_space(18.0);

        // Navigation Items
        let nav_items: [(Tab, &str, Option<String>); 5] = [
            (
                Tab::Dashboard,
                "设备互联",
                if peer_count > 0 {
                    Some(format!("{}", peer_count + 1))
                } else {
                    None
                },
            ),
            (
                Tab::Stream,
                "画面串流",
                if stream_active {
                    Some("LIVE".to_string())
                } else {
                    None
                },
            ),
            (Tab::ClipboardFiles, "剪切板与文件", None),
            (Tab::Hotkeys, "快捷键与手感", None),
            (
                Tab::NetworkOsd,
                "通用设置",
                update_available_ver.as_ref().map(|_| "NEW".to_string()),
            ),
        ];

        for (target, label, badge) in nav_items {
            if sidebar_nav_item(ui, target, self.tab == target, label, badge.as_deref()) {
                self.tab = target;
            }
            ui.add_space(3.0);
        }

        // Bottom Pinned Control Dock
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
            // Split bottom row: Reset | Exit
            ui.horizontal(|ui| {
                let half_w = (ui.available_width() - 6.0) * 0.5;
                if ui
                    .add_sized(
                        [half_w, 28.0],
                        subtle_button("切回本机", TEXT_SECONDARY),
                    )
                    .on_hover_text("双端立即恢复各自本机控制 (Ctrl+Alt+Shift+Esc)")
                    .clicked()
                {
                    self.state.emergency_reset_local();
                }
                ui.add_space(6.0);
                if ui
                    .add_sized(
                        [half_w, 28.0],
                        danger_ghost_button("退出"),
                    )
                    .on_hover_text("释放全部键鼠钩子并彻底退出 PCLink")
                    .clicked()
                {
                    self.state.request_clean_exit();
                }
            });

            ui.add_space(6.0);

            // Pause / Resume full-width button
            let pause_btn = if paused {
                egui::Button::new(RichText::new("恢复共享").size(12.5).color(Color32::WHITE))
                    .fill(ACCENT_AMBER.gamma_multiply(0.85))
                    .stroke(Stroke::NONE)
                    .rounding(Rounding::same(6.0))
            } else {
                subtle_button("暂停共享", TEXT_PRIMARY)
            };
            if ui
                .add_sized([ui.available_width(), 29.0], pause_btn)
                .clicked()
            {
                self.state.toggle_pause();
            }

            ui.add_space(8.0);

            // Compact Update Available Pill if gray rollout matched a newer release
            if let Some(ref new_ver) = update_available_ver {
                if ui
                    .add_sized(
                        [ui.available_width(), 26.0],
                        egui::Button::new(
                            RichText::new(format!("发现新版本 v{}", new_ver))
                                .size(11.5)
                                .color(ACCENT_BLUE),
                        )
                        .fill(Color32::from_rgba_unmultiplied(74, 136, 255, 20))
                        .stroke(Stroke::new(
                            1.0_f32,
                            Color32::from_rgba_unmultiplied(74, 136, 255, 65),
                        ))
                        .rounding(Rounding::same(6.0)),
                    )
                    .on_hover_text("前往通用设置查看更新日志并一键增量升级")
                    .clicked()
                {
                    self.tab = Tab::NetworkOsd;
                }
                ui.add_space(6.0);
            }

            // Compact Elevation Pill if non-admin
            if !self.is_admin {
                if ui
                    .add_sized(
                        [ui.available_width(), 26.0],
                        egui::Button::new(
                            RichText::new("以管理员身份重启")
                                .size(11.5)
                                .color(ACCENT_AMBER),
                        )
                        .fill(Color32::from_rgba_unmultiplied(229, 169, 60, 18))
                        .stroke(Stroke::new(
                            1.0_f32,
                            Color32::from_rgba_unmultiplied(229, 169, 60, 55),
                        ))
                        .rounding(Rounding::same(6.0)),
                    )
                    .on_hover_text("提权后可控制任务管理器及管理员权限窗口")
                    .clicked()
                {
                    if sysutil::relaunch_as_admin() {
                        self.state.request_clean_exit();
                    }
                }
                ui.add_space(8.0);
            }

            // Active Control Status Card
            let (dot_col, state_label, detail_label) = if paused {
                (ACCENT_AMBER, "共享已暂停", "双端保持本机控制".to_string())
            } else if is_local {
                (
                    ACCENT_BLUE,
                    "本机控制",
                    format!("[{}] {}", active.slot, active.name),
                )
            } else {
                (
                    ACCENT_GREEN,
                    "远程控制中",
                    format!("[{}] {}", active.slot, active.name),
                )
            };

            egui::Frame::none()
                .fill(BG_RECESSED)
                .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                .rounding(Rounding::same(7.0))
                .inner_margin(egui::Margin::symmetric(10.0, 9.0))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        draw_status_dot(ui, dot_col);
                        ui.label(RichText::new(state_label).size(12.0).strong().color(TEXT_PRIMARY));
                        if self.is_admin {
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.label(RichText::new("管理员").size(10.5).color(TEXT_MUTED));
                            });
                        }
                    });
                    ui.add_space(3.0);
                    ui.add(
                        egui::Label::new(RichText::new(detail_label).size(11.5).color(TEXT_SECONDARY))
                            .truncate(),
                    );
                });
        });
    }

    fn render_statusbar(&mut self, ui: &mut egui::Ui) {
        let status = self.state.status_log.read().clone();
        let hz_tx = self.state.telemetry.mouse_tx_hz.load(Ordering::Relaxed);
        let hz_rx = self.state.telemetry.mouse_rx_hz.load(Ordering::Relaxed);
        let tx_m = self.state.telemetry.mouse_tx_packets.load(Ordering::Relaxed);
        let rx_m = self.state.telemetry.mouse_rx_packets.load(Ordering::Relaxed);
        let raw_ok = self.state.telemetry.raw_input_active.load(Ordering::Relaxed);
        let ll_fb = self.state.telemetry.ll_fallback_active.load(Ordering::Relaxed);
        let blocked = self
            .state
            .telemetry
            .inject_blocked_count
            .load(Ordering::Relaxed);
        let cap_mode = if ll_fb {
            "LL 兜底"
        } else if raw_ok {
            "RawInput"
        } else {
            "LL 兼容"
        };

        ui.horizontal(|ui| {
            let left_w = (ui.available_width() - 340.0).max(140.0);
            ui.allocate_ui_with_layout(
                Vec2::new(left_w, 18.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.add(
                        egui::Label::new(RichText::new(status).size(11.5).color(TEXT_SECONDARY))
                            .truncate(),
                    );
                },
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let block_part = if blocked > 0 {
                    format!("  ·  权限拦截 {}", blocked)
                } else {
                    String::new()
                };
                ui.label(
                    RichText::new(format!(
                        "发 {} Hz ({})  ·  收 {} Hz ({})  ·  {}{}",
                        hz_tx, tx_m, hz_rx, rx_m, cap_mode, block_part
                    ))
                    .size(11.0)
                    .color(if blocked > 0 { ACCENT_RED } else { TEXT_MUTED }),
                );
            });
        });
    }

    // ========================================================================
    // Page 1: Dashboard (设备互联)
    // ========================================================================
    fn render_dashboard(&mut self, ui: &mut egui::Ui) {
        let cfg = self.state.config.read().clone();
        let active = self.state.active_target.read().clone();
        let peers = self.state.peers_snapshot();
        let cap_kb = self.state.capture_keyboard.load(Ordering::Relaxed);
        let cap_ms = self.state.capture_mouse.load(Ordering::Relaxed);
        let local_ip_display = if self.local_ips.is_empty() {
            "获取中...".to_string()
        } else {
            self.local_ips.join(" / ")
        };

        // Page Header
        page_header(
            ui,
            "设备互联",
            "点击设备卡片、按下快捷键或停靠屏幕边缘即可切换控制焦点",
            |ui| {
                if let Some(first_peer) = peers.first() {
                    if ui
                        .add(subtle_button("测试对方光标", TEXT_SECONDARY))
                        .on_hover_text("向对方发送微小光标位移脉冲，用于验证鼠标通道与注入权限")
                        .clicked()
                    {
                        let pid = first_peer.device_id;
                        let st = Arc::clone(&self.state);
                        std::thread::spawn(move || {
                            for (dx, dy) in [(28, 0), (0, 28), (-28, 0), (0, -28)] {
                                st.send_to_peer(
                                    pid,
                                    crate::protocol::TcpMessage::MouseMoveRel { dx, dy },
                                );
                                std::thread::sleep(Duration::from_millis(60));
                            }
                        });
                        self.state.set_status(format!(
                            "已向 {} 发送光标测试脉冲",
                            first_peer.name
                        ));
                    }
                }
            },
        );

        // Conditional Alert 1: Windows UIPI Injection Blocked
        let inject_blocked = self
            .state
            .telemetry
            .inject_blocked_count
            .load(Ordering::Relaxed);
        if inject_blocked > 0 && !self.is_admin {
            let mut do_relaunch = false;
            inline_alert(
                ui,
                ACCENT_RED,
                &format!(
                    "系统拦截了 {} 次远程鼠标注入，原因通常是当前前台窗口以管理员权限运行。",
                    inject_blocked
                ),
                Some("以管理员重启"),
                || {
                    do_relaunch = true;
                },
            );
            if do_relaunch && sysutil::relaunch_as_admin() {
                self.state.request_clean_exit();
            }
            ui.add_space(12.0);
        }

        // Conditional Alert 2: Slot Conflict
        if let Some(conflict_peer) = peers.iter().find(|p| p.slot == cfg.slot) {
            let mut auto_fix = false;
            inline_alert(
                ui,
                ACCENT_AMBER,
                &format!(
                    "本机与「{}」同为槽位 [{}]，快捷键会优先命中本机。",
                    conflict_peer.name, cfg.slot
                ),
                Some("自动分配空闲槽位"),
                || {
                    auto_fix = true;
                },
            );
            if auto_fix {
                let used: Vec<u8> = peers.iter().map(|p| p.slot).collect();
                if let Some(free_slot) = (1..=4u8).find(|s| !used.contains(s)) {
                    {
                        let mut c = self.state.config.write();
                        c.slot = free_slot;
                        let _ = c.save();
                    }
                    self.state.broadcast_local_meta();
                    self.state
                        .set_status(format!("已将本机槽位调整为 [{}]", free_slot));
                }
            }
            ui.add_space(12.0);
        }

        // Live file transfer progress bar if active
        if let Some(prog) = self.state.transfer_progress.read().clone() {
            render_transfer_progress_card(ui, &prog);
            ui.add_space(12.0);
        }

        // Device Grid (2-column side-by-side when wide enough)
        let local_active = active.device_id == cfg.device_id;
        let local_hk = cfg
            .hotkeys
            .slot_hotkeys
            .get((cfg.slot.saturating_sub(1)) as usize)
            .map(|h| h.display_string())
            .unwrap_or_default();
        let is_local_laptop = cfg.device_name.contains("笔记本") || cfg.slot == 2;

        let avail_w = ui.available_width();
        let gap = 12.0;
        let use_two_cols = avail_w >= 540.0;
        let card_w = if use_two_cols {
            (avail_w - gap) * 0.5
        } else {
            avail_w
        };

        let mut switch_target: Option<u64> = None;
        let mut stream_target: Option<(u64, String, std::net::SocketAddr)> = None;
        let mut copy_ip_target: Option<String> = None;
        let primary_local_ip = self
            .local_ips
            .first()
            .cloned()
            .unwrap_or_default();

        if peers.is_empty() {
            // Side-by-side: Local device card + Clean searching card
            if use_two_cols {
                ui.horizontal_top(|ui| {
                    ui.allocate_ui_with_layout(
                        Vec2::new(card_w, 0.0),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| match render_device_card(
                            ui,
                            DeviceCardProps {
                                slot: cfg.slot,
                                name: &cfg.device_name,
                                subtitle: "本机",
                                ip: &local_ip_display,
                                hotkey: &local_hk,
                                rtt_ms: None,
                                link_tag: None,
                                is_active: local_active,
                                is_local: true,
                                is_laptop_icon: is_local_laptop,
                                forwarding_kb: cap_kb,
                                forwarding_ms: cap_ms,
                                remote_paused: false,
                            },
                        ) {
                            DeviceCardAction::Switch => switch_target = Some(cfg.device_id),
                            DeviceCardAction::CopyIp if !primary_local_ip.is_empty() => {
                                copy_ip_target = Some(primary_local_ip.clone());
                            }
                            _ => {}
                        },
                    );
                    ui.add_space(gap);
                    ui.allocate_ui_with_layout(
                        Vec2::new(card_w, 0.0),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            render_waiting_peer_card(ui, &cfg.group_code);
                        },
                    );
                });
            } else {
                match render_device_card(
                    ui,
                    DeviceCardProps {
                        slot: cfg.slot,
                        name: &cfg.device_name,
                        subtitle: "本机",
                        ip: &local_ip_display,
                        hotkey: &local_hk,
                        rtt_ms: None,
                        link_tag: None,
                        is_active: local_active,
                        is_local: true,
                        is_laptop_icon: is_local_laptop,
                        forwarding_kb: cap_kb,
                        forwarding_ms: cap_ms,
                        remote_paused: false,
                    },
                ) {
                    DeviceCardAction::Switch => switch_target = Some(cfg.device_id),
                    DeviceCardAction::CopyIp if !primary_local_ip.is_empty() => {
                        copy_ip_target = Some(primary_local_ip.clone());
                    }
                    _ => {}
                }
                ui.add_space(10.0);
                render_waiting_peer_card(ui, &cfg.group_code);
            }
        } else if use_two_cols {
            // Render cards in 2-column rows
            let total_cards = 1 + peers.len();
            let rows = (total_cards + 1) / 2;
            for r in 0..rows {
                ui.horizontal_top(|ui| {
                    for c in 0..2 {
                        let idx = r * 2 + c;
                        if idx >= total_cards {
                            break;
                        }
                        if c == 1 {
                            ui.add_space(gap);
                        }
                        ui.allocate_ui_with_layout(
                            Vec2::new(card_w, 0.0),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                if idx == 0 {
                                    match render_device_card(
                                        ui,
                                        DeviceCardProps {
                                            slot: cfg.slot,
                                            name: &cfg.device_name,
                                            subtitle: "本机",
                                            ip: &local_ip_display,
                                            hotkey: &local_hk,
                                            rtt_ms: None,
                                            link_tag: None,
                                            is_active: local_active,
                                            is_local: true,
                                            is_laptop_icon: is_local_laptop,
                                            forwarding_kb: cap_kb,
                                            forwarding_ms: cap_ms,
                                            remote_paused: false,
                                        },
                                    ) {
                                        DeviceCardAction::Switch => {
                                            switch_target = Some(cfg.device_id);
                                        }
                                        DeviceCardAction::CopyIp
                                            if !primary_local_ip.is_empty() =>
                                        {
                                            copy_ip_target = Some(primary_local_ip.clone());
                                        }
                                        _ => {}
                                    }
                                } else {
                                    let p = &peers[idx - 1];
                                    let p_hk = cfg
                                        .hotkeys
                                        .slot_hotkeys
                                        .get((p.slot.saturating_sub(1)) as usize)
                                        .map(|h| h.display_string())
                                        .unwrap_or_default();
                                    let link_tag = peer_link_tag(p, cfg.mouse_transport);
                                    let p_laptop = p.name.contains("笔记本") || p.slot == 2;
                                    match render_device_card(
                                        ui,
                                        DeviceCardProps {
                                            slot: p.slot,
                                            name: &p.name,
                                            subtitle: "局域网设备",
                                            ip: &p.ip,
                                            hotkey: &p_hk,
                                            rtt_ms: Some(p.rtt_ms),
                                            link_tag: Some(&link_tag),
                                            is_active: active.device_id == p.device_id,
                                            is_local: false,
                                            is_laptop_icon: p_laptop,
                                            forwarding_kb: false,
                                            forwarding_ms: false,
                                            remote_paused: p.remote_paused,
                                        },
                                    ) {
                                        DeviceCardAction::Switch => {
                                            switch_target = Some(p.device_id);
                                        }
                                        DeviceCardAction::Stream => {
                                            stream_target = Some((
                                                p.device_id,
                                                p.name.clone(),
                                                p.stream_addr,
                                            ));
                                        }
                                        DeviceCardAction::CopyIp => {
                                            copy_ip_target = Some(p.ip.clone());
                                        }
                                        DeviceCardAction::None => {}
                                    }
                                }
                            },
                        );
                    }
                });
                if r + 1 < rows {
                    ui.add_space(10.0);
                }
            }
        } else {
            match render_device_card(
                ui,
                DeviceCardProps {
                    slot: cfg.slot,
                    name: &cfg.device_name,
                    subtitle: "本机",
                    ip: &local_ip_display,
                    hotkey: &local_hk,
                    rtt_ms: None,
                    link_tag: None,
                    is_active: local_active,
                    is_local: true,
                    is_laptop_icon: is_local_laptop,
                    forwarding_kb: cap_kb,
                    forwarding_ms: cap_ms,
                    remote_paused: false,
                },
            ) {
                DeviceCardAction::Switch => switch_target = Some(cfg.device_id),
                DeviceCardAction::CopyIp if !primary_local_ip.is_empty() => {
                    copy_ip_target = Some(primary_local_ip.clone());
                }
                _ => {}
            }
            for p in &peers {
                ui.add_space(8.0);
                let p_hk = cfg
                    .hotkeys
                    .slot_hotkeys
                    .get((p.slot.saturating_sub(1)) as usize)
                    .map(|h| h.display_string())
                    .unwrap_or_default();
                let link_tag = peer_link_tag(p, cfg.mouse_transport);
                let p_laptop = p.name.contains("笔记本") || p.slot == 2;
                match render_device_card(
                    ui,
                    DeviceCardProps {
                        slot: p.slot,
                        name: &p.name,
                        subtitle: "局域网设备",
                        ip: &p.ip,
                        hotkey: &p_hk,
                        rtt_ms: Some(p.rtt_ms),
                        link_tag: Some(&link_tag),
                        is_active: active.device_id == p.device_id,
                        is_local: false,
                        is_laptop_icon: p_laptop,
                        forwarding_kb: false,
                        forwarding_ms: false,
                        remote_paused: p.remote_paused,
                    },
                ) {
                    DeviceCardAction::Switch => switch_target = Some(p.device_id),
                    DeviceCardAction::Stream => {
                        stream_target = Some((p.device_id, p.name.clone(), p.stream_addr));
                    }
                    DeviceCardAction::CopyIp => copy_ip_target = Some(p.ip.clone()),
                    DeviceCardAction::None => {}
                }
            }
        }

        if let Some(tid) = switch_target {
            self.state.switch_to_device(tid);
        }
        if let Some((pid, pname, saddr)) = stream_target {
            self.stream.start_viewing(pid, pname, saddr);
        }
        if let Some(ip_str) = copy_ip_target {
            if clipboard::write_clipboard_text(&ip_str) {
                self.state
                    .set_status(format!("已复制 IP 地址：{}", ip_str));
            }
        }

        ui.add_space(16.0);

        // Section: Peripheral Sharing + One-Click Desk Scene Presets
        section_card(ui, "本机外设共享与一键场景", |ui| {
            let mut share_kb = cfg.share_keyboard;
            let mut share_ms = cfg.share_mouse;

            setting_row(
                ui,
                "一键桌面场景预设",
                "自动匹配槽位、键鼠共享与屏幕边缘方向，免逐项折腾",
                |ui| {
                    ui.horizontal(|ui| {
                        if ui
                            .add(subtle_button("主控台式机", TEXT_PRIMARY))
                            .on_hover_text("槽位 [1] · 键鼠全共享 · 下边缘停留切向笔记本")
                            .clicked()
                        {
                            {
                                let mut c = self.state.config.write();
                                c.slot = 1;
                                c.share_keyboard = true;
                                c.share_mouse = true;
                                c.edge_switch.enabled = true;
                                c.edge_switch.top = false;
                                c.edge_switch.bottom = true;
                                c.edge_switch.left = false;
                                c.edge_switch.right = false;
                                let _ = c.save();
                            }
                            self.state.recompute_capture_flags();
                            self.state.broadcast_local_meta();
                            self.state.set_status(
                                "已应用「主控台式机」场景：槽位 [1] · 键鼠共享 · 下边缘切换",
                            );
                        }
                        if ui
                            .add(subtle_button("前置笔记本", TEXT_PRIMARY))
                            .on_hover_text("槽位 [2] · 仅共享键盘（触控板永远可用）· 上边缘停留切回台式机")
                            .clicked()
                        {
                            {
                                let mut c = self.state.config.write();
                                c.slot = 2;
                                c.share_keyboard = true;
                                c.share_mouse = false;
                                c.edge_switch.enabled = true;
                                c.edge_switch.top = true;
                                c.edge_switch.bottom = false;
                                c.edge_switch.left = false;
                                c.edge_switch.right = false;
                                let _ = c.save();
                            }
                            self.state.recompute_capture_flags();
                            self.state.broadcast_local_meta();
                            self.state.set_status(
                                "已应用「前置笔记本」场景：槽位 [2] · 仅转发键盘（保留触控板）· 上边缘切换",
                            );
                        }
                        if ui
                            .add(subtle_button("对称双机", TEXT_SECONDARY))
                            .on_hover_text("键鼠全共享 · 开启左右边缘停留自由切换")
                            .clicked()
                        {
                            {
                                let mut c = self.state.config.write();
                                c.share_keyboard = true;
                                c.share_mouse = true;
                                c.edge_switch.enabled = true;
                                c.edge_switch.top = false;
                                c.edge_switch.bottom = false;
                                c.edge_switch.left = true;
                                c.edge_switch.right = true;
                                let _ = c.save();
                            }
                            self.state.recompute_capture_flags();
                            self.state.broadcast_local_meta();
                            self.state
                                .set_status("已应用「对称双机」场景：键鼠全共享 · 左右边缘切换");
                        }
                    });
                },
            );

            row_divider(ui);

            setting_row(
                ui,
                "共享本机键盘",
                "切换至对方设备时，将本机键盘输入实时转发至对方",
                |ui| {
                    if toggle_switch(ui, &mut share_kb).changed() {
                        let mut c = self.state.config.write();
                        c.share_keyboard = share_kb;
                        let _ = c.save();
                        drop(c);
                        self.state.recompute_capture_flags();
                    }
                },
            );

            row_divider(ui);

            setting_row(
                ui,
                "共享本机鼠标",
                "若笔记本仅共享键盘，关闭此项可保持本机触控板光标始终可见",
                |ui| {
                    if toggle_switch(ui, &mut share_ms).changed() {
                        let mut c = self.state.config.write();
                        c.share_mouse = share_ms;
                        let _ = c.save();
                        drop(c);
                        self.state.recompute_capture_flags();
                    }
                },
            );
        });

        ui.add_space(12.0);

        // Section: Screen-Edge Dwell Switching with Interactive Monitor Bezel Diagram
        section_card(ui, "屏幕边缘停留切换", |ui| {
            let mut es = cfg.edge_switch.clone();
            let mut changed = false;

            ui.horizontal(|ui| {
                // Left Controls
                let left_w = (ui.available_width() - 164.0).max(240.0);
                ui.allocate_ui_with_layout(
                    Vec2::new(left_w, 0.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        let edge_sub = format!("当前：{} · 停靠指定外边缘自动切换", es.summary());
                        setting_row(
                            ui,
                            "启用边缘停留自动切换",
                            &edge_sub,
                            |ui| {
                                if toggle_switch(ui, &mut es.enabled).changed() {
                                    changed = true;
                                }
                            },
                        );

                        ui.add_space(10.0);

                        ui.add_enabled_ui(es.enabled, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("停留时长").size(12.5).color(TEXT_SECONDARY),
                                );
                                ui.add_space(6.0);
                                if ui
                                    .add(
                                        egui::Slider::new(&mut es.dwell_secs, 0.2..=5.0)
                                            .step_by(0.1)
                                            .suffix(" 秒"),
                                    )
                                    .changed()
                                {
                                    changed = true;
                                }
                            });
                            ui.add_space(6.0);
                            ui.horizontal_wrapped(|ui| {
                                for (secs, lbl) in [
                                    (0.5f32, "0.5s 极速"),
                                    (1.0f32, "1.0s 流畅"),
                                    (2.0f32, "2.0s 稳妥"),
                                    (3.0f32, "3.0s 防误触"),
                                ] {
                                    let mut active = (es.dwell_secs - secs).abs() < 0.05;
                                    if toggle_chip(ui, lbl, &mut active) {
                                        es.dwell_secs = secs;
                                        changed = true;
                                    }
                                }
                            });
                            ui.add_space(6.0);
                            ui.label(
                                RichText::new("点击右侧屏幕示意边即可启用或取消触发边缘。停靠期间移开光标可随时取消。")
                                    .size(11.5)
                                    .color(TEXT_MUTED),
                            );
                        });
                    },
                );

                ui.add_space(14.0);

                // Right Interactive Monitor Bezel Widget
                ui.add_enabled_ui(es.enabled, |ui| {
                    if interactive_edge_bezel(ui, &mut es) {
                        changed = true;
                    }
                });
            });

            if changed {
                let mut c = self.state.config.write();
                c.edge_switch = es;
                let _ = c.save();
            }
        });

        ui.add_space(12.0);

        // Section: Manual IP Direct Connect
        section_card(ui, "手动直连", |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("目标 IP").size(12.5).color(TEXT_SECONDARY));
                ui.add_space(6.0);
                let edit = ui.add(
                    egui::TextEdit::singleline(&mut self.manual_ip_input)
                        .desired_width(210.0)
                        .hint_text("例如 192.168.31.100"),
                );
                let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if ui.add(subtle_button("连接", TEXT_PRIMARY)).clicked() || enter {
                    let ip = self.manual_ip_input.trim().to_string();
                    if !ip.is_empty() {
                        {
                            let mut c = self.state.config.write();
                            if !c.manual_peers.contains(&ip) {
                                c.manual_peers.push(ip.clone());
                                let _ = c.save();
                            }
                        }
                        self.net.connect_manual(&ip);
                        self.manual_ip_input.clear();
                    }
                }
                ui.label(
                    RichText::new("仅跨网段或自动发现受阻时使用")
                        .size(11.5)
                        .color(TEXT_MUTED),
                );
            });

            let saved_peers = self.state.config.read().manual_peers.clone();
            if !saved_peers.is_empty() {
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("已保存").size(11.5).color(TEXT_MUTED));
                    let mut to_remove: Option<String> = None;
                    let mut to_reconnect: Option<String> = None;
                    for addr in &saved_peers {
                        egui::Frame::none()
                            .fill(BG_RECESSED)
                            .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                            .rounding(Rounding::same(6.0))
                            .inner_margin(egui::Margin::symmetric(6.0, 2.0))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0;
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                RichText::new(addr).size(11.5).color(TEXT_PRIMARY),
                                            )
                                            .fill(Color32::TRANSPARENT)
                                            .stroke(Stroke::NONE),
                                        )
                                        .on_hover_text("点击立即尝试重连此地址")
                                        .clicked()
                                    {
                                        to_reconnect = Some(addr.clone());
                                    }
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                RichText::new("×").size(11.5).color(TEXT_MUTED),
                                            )
                                            .fill(Color32::TRANSPARENT)
                                            .stroke(Stroke::NONE),
                                        )
                                        .on_hover_text("删除此已保存地址")
                                        .clicked()
                                    {
                                        to_remove = Some(addr.clone());
                                    }
                                });
                            });
                    }
                    if let Some(ip) = to_reconnect {
                        self.net.connect_manual(&ip);
                    }
                    if let Some(rm) = to_remove {
                        let mut c = self.state.config.write();
                        c.manual_peers.retain(|x| x != &rm);
                        let _ = c.save();
                    }
                });
            }
        });
    }

    // ========================================================================
    // Page 2: Stream (画面串流)
    // ========================================================================
    fn render_stream_tab(&mut self, ui: &mut egui::Ui) {
        let cfg = self.state.config.read().clone();
        let peers = self.state.peers_snapshot();
        let st = self.state.stream_status.read().clone();

        page_header(
            ui,
            "画面串流",
            "基于 DXGI 桌面捕获与硬件 H.264 编解码的局域网低延迟画面传输",
            |_| {},
        );

        // Active Session Banners
        if st.hosting {
            egui::Frame::none()
                .fill(Color32::from_rgba_unmultiplied(38, 194, 129, 16))
                .stroke(Stroke::new(
                    1.0_f32,
                    Color32::from_rgba_unmultiplied(38, 194, 129, 80),
                ))
                .rounding(Rounding::same(8.0))
                .inner_margin(egui::Margin::symmetric(14.0, 10.0))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        draw_status_dot(ui, ACCENT_GREEN);
                        ui.label(
                            RichText::new(format!(
                                "正在向「{}」推送画面  ·  {:.0} FPS  ·  {}",
                                st.host_viewer_name, st.host_fps, st.host_encoder
                            ))
                            .size(12.5)
                            .color(TEXT_PRIMARY),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.add(danger_ghost_button("停止推送")).clicked() {
                                self.stream.stop_hosting();
                            }
                        });
                    });
                });
            ui.add_space(10.0);
        }

        if st.viewing {
            egui::Frame::none()
                .fill(Color32::from_rgba_unmultiplied(74, 136, 255, 18))
                .stroke(Stroke::new(
                    1.0_f32,
                    Color32::from_rgba_unmultiplied(74, 136, 255, 95),
                ))
                .rounding(Rounding::same(8.0))
                .inner_margin(egui::Margin::symmetric(14.0, 11.0))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.horizontal(|ui| {
                                draw_status_dot(ui, ACCENT_BLUE);
                                ui.label(
                                    RichText::new(format!("正在观看：{}", st.view_peer_name))
                                        .size(13.5)
                                        .strong()
                                        .color(TEXT_PRIMARY),
                                );
                            });
                            ui.label(
                                RichText::new(format!(
                                    "{}  ·  {:.0} FPS  ·  {:.1} Mbps  ·  约 {:.0} ms",
                                    st.view_resolution,
                                    st.view_fps,
                                    st.view_mbps,
                                    st.view_latency_ms
                                ))
                                .size(11.5)
                                .color(TEXT_SECONDARY),
                            );
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.add(danger_ghost_button("关闭画面")).clicked() {
                                self.stream.stop_viewing();
                            }
                        });
                    });
                });
            ui.add_space(10.0);
        }

        if !st.last_error.is_empty() {
            inline_alert(ui, ACCENT_AMBER, &st.last_error, None, || {});
            ui.add_space(10.0);
        }

        // Available Stream Hosts
        section_card(ui, "可观看设备", |ui| {
            if peers.is_empty() {
                ui.label(
                    RichText::new("暂未发现局域网设备。两台电脑连接后即可在此发起低延迟画面串流。")
                        .size(12.5)
                        .color(TEXT_MUTED),
                );
            } else {
                for (i, p) in peers.iter().enumerate() {
                    if i > 0 {
                        row_divider(ui);
                    }
                    ui.horizontal(|ui| {
                        keycap_badge(ui, &format!("{}", p.slot));
                        ui.add_space(4.0);
                        ui.vertical(|ui| {
                            ui.label(
                                RichText::new(&p.name)
                                    .size(13.5)
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            );
                            ui.label(
                                RichText::new(format!("{}  ·  {:.1} ms", p.ip, p.rtt_ms))
                                    .size(11.5)
                                    .color(TEXT_MUTED),
                            );
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.add(primary_button("开始串流")).clicked() {
                                self.stream.start_viewing(
                                    p.device_id,
                                    p.name.clone(),
                                    p.stream_addr,
                                );
                            }
                        });
                    });
                }
            }
        });

        ui.add_space(12.0);

        // Stream Parameters
        section_card(ui, "画质与联动", |ui| {
            let mut sc = cfg.stream.clone();
            let mut changed = false;

            setting_row(ui, "输出分辨率", "按需 GPU 硬件缩放，不修改宿主机桌面分辨率", |ui| {
                if segmented_control(
                    ui,
                    &mut sc.target_height,
                    &[
                        (720u16, "720p"),
                        (900u16, "900p"),
                        (1080u16, "1080p"),
                        (1440u16, "1440p"),
                        (0u16, "原生"),
                    ],
                ) {
                    changed = true;
                }
            });

            row_divider(ui);

            setting_row(ui, "目标帧率", "游戏推荐 60 FPS，办公文档可选 30 FPS 降功耗", |ui| {
                if segmented_control(ui, &mut sc.fps, &[(30u8, "30 FPS"), (60u8, "60 FPS")]) {
                    changed = true;
                }
            });

            row_divider(ui);

            setting_row(ui, "编码码率", "H.264 硬件码率，局域网推荐 20 Mbps", |ui| {
                if segmented_control(
                    ui,
                    &mut sc.bitrate_mbps,
                    &[
                        (8u8, "8M"),
                        (15u8, "15M"),
                        (20u8, "20M"),
                        (30u8, "30M"),
                        (45u8, "45M"),
                    ],
                ) {
                    changed = true;
                }
            });

            row_divider(ui);

            setting_row(
                ui,
                "打开串流时自动切换键鼠控制",
                "进入画面自动切向对方，关闭窗口后双端安全切回本机",
                |ui| {
                    if toggle_switch(ui, &mut sc.auto_switch_control).changed() {
                        changed = true;
                    }
                },
            );

            row_divider(ui);

            setting_row(
                ui,
                "允许局域网设备串流本机画面",
                "仅在对方发起观看时启动编码，闲置时零 GPU 占用",
                |ui| {
                    if toggle_switch(ui, &mut sc.allow_host).changed() {
                        changed = true;
                    }
                },
            );

            if changed {
                let mut c = self.state.config.write();
                c.stream = sc;
                let _ = c.save();
            }
        });

        ui.add_space(10.0);
        ui.label(
            RichText::new("操作提示：在串流窗口内双击画面或按 F11 / Alt+Enter 切换全屏，按 Esc 退出全屏；游戏建议设置为无边框窗口化。")
                .size(11.5)
                .color(TEXT_MUTED),
        );
    }

    // ========================================================================
    // Page 3: Clipboard & Files (剪切板与文件)
    // ========================================================================
    fn render_clipboard_tab(&mut self, ui: &mut egui::Ui) {
        let cfg = self.state.config.read().clone();
        let mut clip = cfg.clipboard_sync.clone();
        let mut changed = false;
        let has_peers = !self.state.peers.read().is_empty();

        page_header(
            ui,
            "剪切板与文件",
            "独立 TCP 45681 通道传输 · 支持 Ctrl+C/V 或直接把文件拖到任意窗口发送",
            |ui| {
                if ui
                    .add_enabled(has_peers, primary_button("发送文件"))
                    .on_disabled_hover_text("请先连接局域网设备")
                    .clicked()
                {
                    let transfer = Arc::clone(&self.transfer);
                    std::thread::spawn(move || {
                        let files = clipboard::pick_files_native_dialog();
                        if !files.is_empty() {
                            transfer.broadcast_job(BulkJob::Files(files));
                        }
                    });
                }
            },
        );

        if let Some(prog) = self.state.transfer_progress.read().clone() {
            render_transfer_progress_card(ui, &prog);
            ui.add_space(12.0);
        }

        section_card(ui, "同步策略", |ui| {
            setting_row(
                ui,
                "跨设备剪切板同步",
                "在一台电脑按下 Ctrl+C，另一台可直接 Ctrl+V 粘贴",
                |ui| {
                    if toggle_switch(ui, &mut clip.enabled).changed() {
                        changed = true;
                    }
                },
            );

            ui.add_enabled_ui(clip.enabled, |ui| {
                row_divider(ui);
                setting_row(
                    ui,
                    "同步内容类型",
                    "按需开关文字、系统截图与资源管理器文件同步",
                    |ui| {
                        ui.horizontal(|ui| {
                            if toggle_chip(ui, "文字", &mut clip.sync_text) {
                                changed = true;
                            }
                            if toggle_chip(ui, "截图图片", &mut clip.sync_image) {
                                changed = true;
                            }
                            if toggle_chip(ui, "文件与文件夹", &mut clip.sync_files) {
                                changed = true;
                            }
                        });
                    },
                );

                row_divider(ui);
                setting_row(
                    ui,
                    "自动同步文件上限",
                    "超过该体积的文件复制不会被自动推送",
                    |ui| {
                        if segmented_control(
                            ui,
                            &mut clip.max_file_mb,
                            &[
                                (50u32, "50 MB"),
                                (200u32, "200 MB"),
                                (500u32, "500 MB"),
                                (2048u32, "2 GB"),
                            ],
                        ) {
                            changed = true;
                        }
                    },
                );

                row_divider(ui);
                setting_row(
                    ui,
                    "接收完成桌面提示",
                    "收到对方截图或文件后弹出可粘贴提示",
                    |ui| {
                        if toggle_switch(ui, &mut clip.notify_osd).changed() {
                            changed = true;
                        }
                    },
                );
            });

            if changed {
                let mut c = self.state.config.write();
                c.clipboard_sync = clip;
                let _ = c.save();
            }

            row_divider(ui);

            let root = transfer::clipboard_files_root();
            let root_str = root.display().to_string();
            setting_row(ui, "接收缓存目录", &root_str, |ui| {
                ui.horizontal(|ui| {
                    if ui.add(subtle_button("打开目录", TEXT_PRIMARY)).clicked() {
                        let _ = std::fs::create_dir_all(&root);
                        clipboard::open_folder_in_explorer(&root);
                    }
                    if ui.add(subtle_button("清理缓存", TEXT_SECONDARY)).clicked() {
                        let removed = transfer::cleanup_old_batches(0);
                        self.state
                            .set_status(format!("已清理 {} 批历史接收缓存", removed));
                    }
                });
            });
        });

        ui.add_space(12.0);

        // Recent Transfer History
        section_card(ui, "最近同步记录", |ui| {
            let hist = self.state.transfer_history.read().clone();
            if hist.is_empty() {
                ui.label(
                    RichText::new("暂无同步记录。在任一设备复制文字、截图或文件后将在此显示。")
                        .size(12.5)
                        .color(TEXT_MUTED),
                );
            } else {
                for (i, rec) in hist.iter().enumerate() {
                    if i > 0 {
                        row_divider(ui);
                    }
                    ui.horizontal(|ui| {
                        let (dir_sym, dir_col) = if rec.is_outgoing {
                            ("发出", ACCENT_BLUE)
                        } else {
                            ("收到", ACCENT_GREEN)
                        };
                        let kind_txt = match rec.kind {
                            TransferKind::Text => "文字",
                            TransferKind::Image => "图片",
                            TransferKind::Files => "文件",
                        };
                        ui.label(RichText::new(dir_sym).size(11.5).strong().color(dir_col));
                        keycap_badge(ui, kind_txt);
                        ui.add_space(2.0);
                        let summary_w = (ui.available_width() - 220.0).max(120.0);
                        ui.allocate_ui_with_layout(
                            Vec2::new(summary_w, 0.0),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&rec.summary).size(12.5).color(TEXT_PRIMARY),
                                    )
                                    .truncate(),
                                );
                                if let Some(ref prev) = rec.text_preview {
                                    let clean = prev.replace('\n', " ").replace('\r', "");
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(clean).size(11.0).color(TEXT_MUTED),
                                        )
                                        .truncate(),
                                    );
                                }
                            },
                        );

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if let Some(ref dir) = rec.saved_dir {
                                if ui.add(subtle_button("打开位置", TEXT_SECONDARY)).clicked() {
                                    clipboard::open_folder_in_explorer(dir);
                                }
                            }
                            if !rec.saved_paths.is_empty()
                                && !rec.is_outgoing
                                && ui.add(subtle_button("重新复制", TEXT_PRIMARY)).clicked()
                            {
                                let _ = clipboard::write_clipboard_files(&rec.saved_paths);
                                self.state.set_status("已重新写入剪切板，可直接按 Ctrl+V");
                            }
                            if let Some(ref txt) = rec.full_text {
                                if ui.add(subtle_button("复制文字", TEXT_PRIMARY)).clicked() {
                                    if clipboard::write_clipboard_text(txt) {
                                        self.state.set_status("已将历史文字重新写入剪切板");
                                    }
                                }
                            }
                            ui.label(
                                RichText::new(format!(
                                    "{}  ·  {}  ·  {}",
                                    rec.peer_name,
                                    transfer::format_bytes(rec.size_bytes),
                                    rec.time_label
                                ))
                                .size(11.0)
                                .color(TEXT_MUTED),
                            );
                        });
                    });
                }
            }
        });
    }

    // ========================================================================
    // Page 4: Hotkeys & Mouse Feel (快捷键与手感)
    // ========================================================================
    fn render_hotkeys_tab(&mut self, ui: &mut egui::Ui) {
        let cfg = self.state.config.read().clone();

        page_header(
            ui,
            "快捷键与手感",
            "全局设备切换快捷键与高轮询率鼠标传输调优",
            |_| {},
        );

        // Hotkey Preset & Bindings
        section_card(ui, "设备切换快捷键", |ui| {
            let mut preset_idx: u8 = if cfg.hotkeys.uses_capslock_layer() {
                1
            } else if cfg.hotkeys.slot_hotkeys[0].modifiers.right_alt_only {
                2
            } else if cfg.hotkeys.slot_hotkeys[0].modifiers.ctrl
                && cfg.hotkeys.slot_hotkeys[0].modifiers.alt
            {
                0
            } else {
                3
            };

            setting_row(
                ui,
                "快捷方案预设",
                "使用 CapsLock 方案时，单独轻按 CapsLock 仍保持正常大小写切换",
                |ui| {
                    if segmented_control(
                        ui,
                        &mut preset_idx,
                        &[(0u8, "Ctrl + Alt"), (1u8, "CapsLock"), (2u8, "Right Alt")],
                    ) {
                        let mut c = self.state.config.write();
                        let ms_btn = c.hotkeys.mouse_switch_button;
                        c.hotkeys = match preset_idx {
                            1 => HotkeyConfig::preset_capslock(),
                            2 => HotkeyConfig::preset_right_alt(),
                            _ => HotkeyConfig::preset_ctrl_alt(),
                        };
                        c.hotkeys.mouse_switch_button = ms_btn;
                        let _ = c.save();
                        drop(c);
                        self.state.notify_hook_sync();
                        self.state.set_status("已更新快捷键预设方案");
                    }
                },
            );

            row_divider(ui);

            let rows: [(RecordTarget, &str, HotkeySpec); 5] = [
                (
                    RecordTarget::Slot(0),
                    "切换至设备 [1]",
                    cfg.hotkeys.slot_hotkeys[0],
                ),
                (
                    RecordTarget::Slot(1),
                    "切换至设备 [2]",
                    cfg.hotkeys.slot_hotkeys[1],
                ),
                (
                    RecordTarget::Slot(2),
                    "切换至设备 [3]",
                    cfg.hotkeys.slot_hotkeys[2],
                ),
                (
                    RecordTarget::Slot(3),
                    "切换至设备 [4]",
                    cfg.hotkeys.slot_hotkeys[3],
                ),
                (
                    RecordTarget::Toggle,
                    "在设备间轮换切换",
                    cfg.hotkeys.toggle_hotkey,
                ),
            ];

            for (i, (target, label, spec)) in rows.into_iter().enumerate() {
                if i > 0 {
                    ui.add_space(6.0);
                }
                let is_rec = matches!(&self.recording, Some((t, _)) if *t == target);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(label).size(12.5).color(TEXT_PRIMARY));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if spec.enabled {
                            if ui.add(subtle_button("清除", TEXT_MUTED)).clicked() {
                                {
                                    let mut c = self.state.config.write();
                                    match target {
                                        RecordTarget::Slot(idx) => {
                                            c.hotkeys.slot_hotkeys[idx] = HotkeySpec::disabled();
                                        }
                                        RecordTarget::Toggle => {
                                            c.hotkeys.toggle_hotkey = HotkeySpec::disabled();
                                        }
                                    }
                                    let _ = c.save();
                                }
                                self.state.notify_hook_sync();
                            }
                        } else {
                            ui.add_space(46.0);
                        }

                        let btn_text = if is_rec {
                            RichText::new("请按下组合键  ·  Esc 取消")
                                .size(12.0)
                                .color(ACCENT_AMBER)
                        } else {
                            RichText::new(spec.display_string())
                                .size(12.0)
                                .color(if spec.enabled {
                                    TEXT_PRIMARY
                                } else {
                                    TEXT_MUTED
                                })
                        };
                        let btn = egui::Button::new(btn_text)
                            .min_size(Vec2::new(196.0, 26.0))
                            .fill(if is_rec {
                                Color32::from_rgba_unmultiplied(229, 169, 60, 20)
                            } else {
                                BG_RECESSED
                            })
                            .stroke(Stroke::new(
                                1.0_f32,
                                if is_rec { ACCENT_AMBER } else { BORDER_SUBTLE },
                            ))
                            .rounding(Rounding::same(5.0));

                        if ui.add(btn).clicked() {
                            if is_rec {
                                self.state.stop_hotkey_recording();
                                self.recording = None;
                            } else {
                                let rx = self.state.start_hotkey_recording();
                                self.recording = Some((target, rx));
                            }
                        }
                    });
                });
            }

            row_divider(ui);

            let mut selected_btn = cfg.hotkeys.mouse_switch_button;
            setting_row(
                ui,
                "鼠标侧键切换",
                "使用鼠标侧键一键在设备间轮换控制",
                |ui| {
                    if segmented_control(
                        ui,
                        &mut selected_btn,
                        &[
                            (MouseSwitchButton::Disabled, "关闭"),
                            (MouseSwitchButton::XButton1, "后退键 X1"),
                            (MouseSwitchButton::XButton2, "前进键 X2"),
                        ],
                    ) {
                        {
                            let mut c = self.state.config.write();
                            c.hotkeys.mouse_switch_button = selected_btn;
                            let _ = c.save();
                        }
                        self.state.notify_hook_sync();
                    }
                },
            );
        });

        ui.add_space(12.0);

        // Mouse Feel & Transport
        section_card(ui, "鼠标手感与传输通道", |ui| {
            let mut sens = cfg.mouse_sensitivity;
            setting_row(
                ui,
                "远程接收灵敏度",
                "跨分辨率控制时可单独调整接收端倍率，内置亚像素精度补偿",
                |ui| {
                    ui.horizontal(|ui| {
                        let resp = ui.add(
                            egui::Slider::new(&mut sens, 0.4..=2.5)
                                .step_by(0.05)
                                .suffix("x"),
                        );
                        if ui.add(subtle_button("重置", TEXT_SECONDARY)).clicked() {
                            sens = 1.0;
                            {
                                let mut c = self.state.config.write();
                                c.mouse_sensitivity = sens;
                                let _ = c.save();
                            }
                            self.state.sync_mouse_tuning_atomics();
                        }
                        if resp.changed() {
                            {
                                let mut c = self.state.config.write();
                                c.mouse_sensitivity = sens;
                                let _ = c.save();
                            }
                            self.state.sync_mouse_tuning_atomics();
                        }
                    });
                },
            );

            row_divider(ui);

            let mut coalesce = cfg.mouse_coalesce_us;
            setting_row(
                ui,
                "发送轮询频率",
                "高刷电竞鼠标建议 1000 Hz 或直通，Wi-Fi 拥挤环境可选 666 Hz",
                |ui| {
                    if segmented_control(
                        ui,
                        &mut coalesce,
                        &[
                            (0u32, "直通"),
                            (1000u32, "1000 Hz"),
                            (1500u32, "666 Hz"),
                            (2500u32, "400 Hz"),
                        ],
                    ) {
                        {
                            let mut c = self.state.config.write();
                            c.mouse_coalesce_us = coalesce;
                            let _ = c.save();
                        }
                        self.state.sync_mouse_tuning_atomics();
                    }
                },
            );

            row_divider(ui);

            let mut mode = cfg.mouse_transport;
            setting_row(
                ui,
                "鼠标传输通道",
                "自动模式优先 UDP，受防火墙拦截或丢包时自动降级 TCP 隧道",
                |ui| {
                    if segmented_control(
                        ui,
                        &mut mode,
                        &[
                            (MouseTransportMode::Auto, "自动"),
                            (MouseTransportMode::ForceTcp, "仅 TCP"),
                            (MouseTransportMode::ForceUdp, "仅 UDP"),
                        ],
                    ) {
                        {
                            let mut c = self.state.config.write();
                            c.mouse_transport = mode;
                            let _ = c.save();
                        }
                        self.state.sync_mouse_tuning_atomics();
                    }
                },
            );
        });

        ui.add_space(10.0);
        ui.label(
            RichText::new("紧急恢复本机控制：键盘按下 Ctrl + Alt + Shift + Esc，或鼠标中键快速连按 3 次（台式机无键盘时亦可用）。")
                .size(11.5)
                .color(TEXT_MUTED),
        );
    }

    // ========================================================================
    // Page 5: General & Network Settings (通用设置)
    // ========================================================================
    fn render_network_osd_tab(&mut self, ui: &mut egui::Ui) {
        let cfg = self.state.config.read().clone();

        page_header(
            ui,
            "通用设置",
            "本机身份标识、局域网配对口令与桌面系统集成",
            |_| {},
        );

        // Local Identity
        section_card(ui, "本机身份", |ui| {
            let mut name = cfg.device_name.clone();
            let mut slot = cfg.slot;
            let mut changed = false;

            setting_row(ui, "显示名称", "在局域网对方设备列表中展示的名称", |ui| {
                if ui
                    .add(egui::TextEdit::singleline(&mut name).desired_width(220.0))
                    .changed()
                {
                    changed = true;
                }
            });

            row_divider(ui);

            setting_row(ui, "设备槽位", "对应快捷键数字编号，建议台式机 1、笔记本 2", |ui| {
                if segmented_control(
                    ui,
                    &mut slot,
                    &[(1u8, "槽位 1"), (2u8, "槽位 2"), (3u8, "槽位 3"), (4u8, "槽位 4")],
                ) {
                    changed = true;
                }
            });

            if changed {
                {
                    let mut c = self.state.config.write();
                    c.device_name = name;
                    c.slot = slot;
                    let _ = c.save();
                }
                self.state.broadcast_local_meta();
            }
        });

        ui.add_space(12.0);

        // Network & Security
        section_card(ui, "网络与安全", |ui| {
            setting_row(
                ui,
                "配对口令",
                "同一局域网内口令一致的设备将自动完成双向校验并互联",
                |ui| {
                    ui.horizontal(|ui| {
                        ui.add(egui::TextEdit::singleline(&mut self.pin_draft).desired_width(150.0));
                        let dirty = self.pin_draft.trim() != cfg.group_code;
                        if ui
                            .add_enabled(
                                dirty && !self.pin_draft.trim().is_empty(),
                                primary_button("应用并重连"),
                            )
                            .clicked()
                        {
                            let new_pin = self.pin_draft.trim().to_string();
                            {
                                let mut c = self.state.config.write();
                                c.group_code = new_pin.clone();
                                let _ = c.save();
                            }
                            self.state.refresh_group_key();
                            self.state.disconnect_all_peers();
                            self.state
                                .set_status(format!("配对口令已更新为「{}」，正在重新发现设备", new_pin));
                        }
                    });
                },
            );

            row_divider(ui);

            let ports_desc = format!(
                "UDP {}, {}  ·  TCP {}, {}, {}",
                cfg.discovery_port, cfg.udp_port, cfg.tcp_port, cfg.bulk_port, cfg.stream_port
            );
            setting_row(ui, "Windows 防火墙", &ports_desc, |ui| {
                if ui.add(subtle_button("一键放行端口", TEXT_PRIMARY)).clicked() {
                    match sysutil::configure_windows_firewall(
                        cfg.discovery_port,
                        cfg.tcp_port,
                        cfg.udp_port,
                        cfg.bulk_port,
                        cfg.stream_port,
                    ) {
                        Ok(msg) => self.state.set_status(msg),
                        Err(err) => self.state.set_status(err),
                    }
                }
            });
        });

        ui.add_space(12.0);

        // OSD & System Behavior
        section_card(ui, "桌面提示与系统行为", |ui| {
            let mut osd_on = cfg.osd_enabled;
            let mut corner = cfg.osd_corner;
            let mut close_tray = cfg.close_to_tray;
            let mut start_min = cfg.start_minimized;

            setting_row(
                ui,
                "切换桌面悬浮提示",
                "不抢占前台焦点、点击完全穿透的原生悬浮条",
                |ui| {
                    ui.horizontal(|ui| {
                        if ui.add(subtle_button("预览", TEXT_SECONDARY)).clicked() {
                            let a = self.state.active_target.read().clone();
                            let is_local = a.device_id == self.state.local_device_id();
                            self.state.push_osd(OsdNotification {
                                slot: a.slot,
                                target_name: a.name,
                                is_local,
                                subtitle: "悬浮提示预览 · 0.5 ms".to_string(),
                                progress: None,
                            });
                        }
                        ui.add_space(4.0);
                        if toggle_switch(ui, &mut osd_on).changed() {
                            let mut c = self.state.config.write();
                            c.osd_enabled = osd_on;
                            let _ = c.save();
                        }
                    });
                },
            );

            row_divider(ui);

            setting_row(ui, "悬浮提示位置", "选择桌面悬浮提示条停靠的屏幕方位", |ui| {
                if segmented_control(
                    ui,
                    &mut corner,
                    &[
                        (OsdCorner::BottomCenter, OsdCorner::BottomCenter.label()),
                        (OsdCorner::BottomRight, OsdCorner::BottomRight.label()),
                        (OsdCorner::TopRight, OsdCorner::TopRight.label()),
                        (OsdCorner::TopCenter, OsdCorner::TopCenter.label()),
                    ],
                ) {
                    let mut c = self.state.config.write();
                    c.osd_corner = corner;
                    let _ = c.save();
                }
            });

            row_divider(ui);

            setting_row(
                ui,
                "开机自动启动",
                "登录 Windows 后静默最小化至系统托盘运行",
                |ui| {
                    if toggle_switch(ui, &mut self.autostart_enabled).changed() {
                        match sysutil::set_autostart_enabled(self.autostart_enabled) {
                            Ok(()) => {
                                self.state.set_status(if self.autostart_enabled {
                                    "已开启开机自动启动"
                                } else {
                                    "已关闭开机自动启动"
                                });
                            }
                            Err(e) => {
                                self.autostart_enabled = sysutil::is_autostart_enabled();
                                self.state.set_status(e);
                            }
                        }
                    }
                },
            );

            row_divider(ui);

            setting_row(
                ui,
                "关闭窗口时隐藏到托盘",
                "点击右上角关闭按钮后保持后台连接与键鼠共享",
                |ui| {
                    if toggle_switch(ui, &mut close_tray).changed() {
                        let mut c = self.state.config.write();
                        c.close_to_tray = close_tray;
                        let _ = c.save();
                    }
                },
            );

            row_divider(ui);

            setting_row(
                ui,
                "启动时默认最小化",
                "手动打开 PCLink 时直接隐藏至右下角系统托盘",
                |ui| {
                    if toggle_switch(ui, &mut start_min).changed() {
                        let mut c = self.state.config.write();
                        c.start_minimized = start_min;
                        let _ = c.save();
                    }
                },
            );
        });

        ui.add_space(12.0);

        // Software Updates & Gray-Rollout Incremental Upgrade Card
        section_card(ui, "版本与灰度增量更新", |ui| {
            let version = env!("CARGO_PKG_VERSION");
            let upd_status = self.state.update_status.read().clone();
            let bucket = self.updater.current_bucket();
            let mut auto_check = cfg.update.auto_check;
            let mut is_beta = cfg.update.channel.eq_ignore_ascii_case("beta");
            let is_busy = matches!(
                upd_status,
                UpdateStatus::Checking
                    | UpdateStatus::Downloading { .. }
                    | UpdateStatus::Installing { .. }
            );
            let channel_label = if is_beta { "体验版 (beta)" } else { "稳定版 (stable)" };

            setting_row(
                ui,
                &format!("当前版本 v{}", version),
                &format!(
                    "{}  ·  本机灰度分桶 #{:02}  ·  支持 FastCDC 块级增量更新",
                    channel_label, bucket
                ),
                |ui| {
                    ui.horizontal(|ui| {
                        let check_lbl = if matches!(upd_status, UpdateStatus::Checking) {
                            "检查中..."
                        } else {
                            "检查更新"
                        };
                        if ui
                            .add_enabled(!is_busy, subtle_button(check_lbl, TEXT_PRIMARY))
                            .clicked()
                        {
                            self.updater.check_now(true);
                        }
                    });
                },
            );

            // Live status panel (only shown once checked or an update hits)
            match &upd_status {
                UpdateStatus::Idle => {}
                UpdateStatus::Checking => {
                    ui.add_space(8.0);
                    inline_alert(
                        ui,
                        ACCENT_BLUE,
                        "正在通过加密 HTTPS 查询发布平台最新灰度版本...",
                        None,
                        || {},
                    );
                }
                UpdateStatus::UpToDate {
                    latest_version,
                    rollout_percent,
                    bucket,
                    held_back_by_rollout,
                } => {
                    ui.add_space(8.0);
                    let msg = if *held_back_by_rollout {
                        format!(
                            "当前 v{} 已是可用最新版（v{} 正在 {}% 灰度放量中，本机分桶 #{:02}）",
                            version, latest_version, rollout_percent, bucket
                        )
                    } else {
                        format!("当前 v{} 已是最新版本", version)
                    };
                    inline_alert(ui, ACCENT_GREEN, &msg, None, || {});
                }
                UpdateStatus::Available(info) => {
                    ui.add_space(10.0);
                    egui::Frame::none()
                        .fill(BG_RECESSED)
                        .stroke(Stroke::new(1.0_f32, ACCENT_BLUE.gamma_multiply(0.65)))
                        .rounding(Rounding::same(8.0))
                        .inner_margin(egui::Margin::symmetric(13.0, 11.0))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                draw_status_dot(ui, ACCENT_BLUE);
                                ui.label(
                                    RichText::new(format!("发现新版本 v{}", info.version))
                                        .size(13.0)
                                        .strong()
                                        .color(TEXT_PRIMARY),
                                );
                                if info.rollout_percent < 100 {
                                    keycap_badge(ui, &format!("灰度 {}%", info.rollout_percent));
                                }
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let date_part = info
                                            .published_at
                                            .split('T')
                                            .next()
                                            .filter(|s| !s.is_empty())
                                            .map(|d| format!("{} · ", d))
                                            .unwrap_or_default();
                                        ui.label(
                                            RichText::new(format!(
                                                "{}整包 {} · 自动增量复用",
                                                date_part,
                                                transfer::format_bytes(info.total_size)
                                            ))
                                            .size(11.0)
                                            .color(TEXT_MUTED),
                                        );
                                    },
                                );
                            });

                            if !info.notes.trim().is_empty() {
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new(info.notes.trim())
                                        .size(11.5)
                                        .color(TEXT_SECONDARY),
                                );
                            }

                            ui.add_space(9.0);
                            ui.horizontal(|ui| {
                                if ui.add(primary_button("增量更新并重启")).clicked() {
                                    self.updater.download_and_install();
                                }
                                let fallback_url = info.installer_url.clone().unwrap_or_else(|| {
                                    format!(
                                        "{}/v1/installer/{}/{}/latest",
                                        UPDATE_SERVER_BASE_URL, UPDATE_APP_NAME, UPDATE_PLATFORM
                                    )
                                });
                                if ui
                                    .add(subtle_button("浏览器下载安装包", TEXT_SECONDARY))
                                    .clicked()
                                {
                                    sysutil::open_external_url(&fallback_url);
                                }
                            });
                        });
                }
                UpdateStatus::Downloading {
                    version: new_ver,
                    done_chunks,
                    total_chunks,
                    downloaded_bytes,
                    reused_bytes,
                    total_bytes,
                } => {
                    ui.add_space(10.0);
                    let frac = (*done_chunks as f32 / (*total_chunks).max(1) as f32).clamp(0.0, 1.0);
                    egui::Frame::none()
                        .fill(BG_RECESSED)
                        .stroke(Stroke::new(1.0_f32, ACCENT_BLUE.gamma_multiply(0.55)))
                        .rounding(Rounding::same(8.0))
                        .inner_margin(egui::Margin::symmetric(13.0, 10.0))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "正在拉取增量更新 v{} ({}/{})",
                                        new_ver, done_chunks, total_chunks
                                    ))
                                    .size(12.5)
                                    .strong()
                                    .color(TEXT_PRIMARY),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new(format!(
                                                "本地复用 {} · 下载 {} / 共 {}",
                                                transfer::format_bytes(*reused_bytes),
                                                transfer::format_bytes(*downloaded_bytes),
                                                transfer::format_bytes(*total_bytes)
                                            ))
                                            .size(11.0)
                                            .color(TEXT_SECONDARY),
                                        );
                                    },
                                );
                            });
                            ui.add_space(7.0);
                            ui.add(
                                egui::ProgressBar::new(frac)
                                    .desired_height(6.0)
                                    .fill(ACCENT_BLUE),
                            );
                        });
                }
                UpdateStatus::ReadyToInstall(staged) => {
                    ui.add_space(10.0);
                    inline_alert(
                        ui,
                        ACCENT_GREEN,
                        &format!(
                            "v{} 已下载并完成 SHA-256 校验（复用 {} / 下载 {}）",
                            staged.version,
                            transfer::format_bytes(staged.reused_bytes),
                            transfer::format_bytes(staged.downloaded_bytes)
                        ),
                        Some("立即重启安装"),
                        || {
                            self.updater.download_and_install();
                        },
                    );
                }
                UpdateStatus::Installing { version: new_ver } => {
                    ui.add_space(8.0);
                    inline_alert(
                        ui,
                        ACCENT_BLUE,
                        &format!("正在原子替换并重启至 PCLink v{}...", new_ver),
                        None,
                        || {},
                    );
                }
                UpdateStatus::Error(err) => {
                    ui.add_space(8.0);
                    inline_alert(ui, ACCENT_AMBER, err, Some("重试"), || {
                        self.updater.check_now(true);
                    });
                }
            }

            row_divider(ui);

            setting_row(
                ui,
                "启动时自动检查更新",
                "静默查询发布平台，仅在命中灰度放量且存在新版时提示",
                |ui| {
                    if toggle_switch(ui, &mut auto_check).changed() {
                        let mut c = self.state.config.write();
                        c.update.auto_check = auto_check;
                        let _ = c.save();
                    }
                },
            );

            row_divider(ui);

            setting_row(
                ui,
                "更新发布轨道",
                "默认跟随正式版轨道，切换为体验版可优先接收灰度预览",
                |ui| {
                    if segmented_control(ui, &mut is_beta, &[(false, "稳定版"), (true, "体验版")]) {
                        {
                            let mut c = self.state.config.write();
                            c.update.channel = if is_beta {
                                "beta".to_string()
                            } else {
                                "stable".to_string()
                            };
                            let _ = c.save();
                        }
                        self.updater.check_now(true);
                    }
                },
            );
        });

        ui.add_space(12.0);

        // About & Contact Author Card (version read dynamically from Cargo metadata)
        section_card(ui, "关于 PCLink", |ui| {
            let version = env!("CARGO_PKG_VERSION");
            setting_row(
                ui,
                &format!("PCLink v{}", version),
                "Windows 原生局域网键鼠互通、共享剪切板与低延迟画面串流（MIT 开源协议）",
                |ui| {
                    keycap_badge(ui, "MIT");
                },
            );

            row_divider(ui);

            setting_row(ui, "作者与联系方式", "Caoyuhao  ·  1245507952@qq.com", |ui| {
                ui.horizontal(|ui| {
                    if ui.add(subtle_button("发送邮件", TEXT_SECONDARY)).clicked() {
                        sysutil::open_external_url("mailto:1245507952@qq.com?subject=PCLink");
                    }
                    if ui.add(subtle_button("个人主页", TEXT_PRIMARY)).clicked() {
                        sysutil::open_external_url("https://www.clblog.online");
                    }
                });
            });

            row_divider(ui);

            setting_row(
                ui,
                "开源仓库与问题反馈",
                "https://github.com/FortC/pclink",
                |ui| {
                    ui.horizontal(|ui| {
                        if ui.add(subtle_button("反馈 Issue", TEXT_SECONDARY)).clicked() {
                            sysutil::open_external_url("https://github.com/FortC/pclink/issues");
                        }
                        if ui.add(subtle_button("访问仓库", TEXT_PRIMARY)).clicked() {
                            sysutil::open_external_url("https://github.com/FortC/pclink");
                        }
                    });
                },
            );

            row_divider(ui);

            let cfg_path = crate::config::AppConfig::config_path();
            let cfg_path_str = cfg_path.display().to_string();
            setting_row(ui, "配置与运行日志目录", &cfg_path_str, |ui| {
                if let Some(dir) = cfg_path.parent() {
                    if ui.add(subtle_button("打开目录", TEXT_SECONDARY)).clicked() {
                        clipboard::open_folder_in_explorer(dir);
                    }
                }
            });
        });
    }
}

// ============================================================================
// Crafted Native UI Components & Custom Vector Icons (Zero Emojis!)
// ============================================================================

fn peer_link_tag(p: &crate::state::PeerSnapshot, mode: MouseTransportMode) -> String {
    if p.remote_paused {
        return "已暂停".to_string();
    }
    let transport = match mode {
        MouseTransportMode::ForceTcp => "TCP",
        MouseTransportMode::ForceUdp => "UDP",
        MouseTransportMode::Auto => {
            if p.udp_verified {
                "UDP"
            } else {
                "TCP"
            }
        }
    };
    if p.bulk_connected {
        format!("{} · 文件就绪", transport)
    } else {
        transport.to_string()
    }
}

fn page_header(
    ui: &mut egui::Ui,
    title: &str,
    subtitle: &str,
    right_action: impl FnOnce(&mut egui::Ui),
) {
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.label(RichText::new(title).size(19.0).strong().color(TEXT_PRIMARY));
            ui.add_space(2.0);
            ui.label(RichText::new(subtitle).size(12.0).color(TEXT_MUTED));
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), right_action);
    });
    ui.add_space(16.0);
}

fn section_card(ui: &mut egui::Ui, title: &str, add_contents: impl FnOnce(&mut egui::Ui)) {
    ui.label(
        RichText::new(title)
            .size(12.0)
            .strong()
            .color(TEXT_SECONDARY),
    );
    ui.add_space(6.0);
    egui::Frame::none()
        .fill(BG_SURFACE)
        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
        .rounding(Rounding::same(8.0))
        .inner_margin(egui::Margin::symmetric(16.0, 13.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add_contents(ui);
        });
}

fn setting_row(
    ui: &mut egui::Ui,
    title: &str,
    subtitle: &str,
    control: impl FnOnce(&mut egui::Ui),
) {
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.label(RichText::new(title).size(13.0).color(TEXT_PRIMARY));
            if !subtitle.is_empty() {
                ui.add_space(1.0);
                ui.label(RichText::new(subtitle).size(11.5).color(TEXT_MUTED));
            }
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), control);
    });
}

fn row_divider(ui: &mut egui::Ui) {
    ui.add_space(9.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
    ui.painter().hline(
        rect.x_range(),
        rect.center().y,
        Stroke::new(1.0_f32, BORDER_DIVIDER),
    );
    ui.add_space(9.0);
}

fn inline_alert(
    ui: &mut egui::Ui,
    accent: Color32,
    message: &str,
    action_label: Option<&str>,
    on_action: impl FnOnce(),
) {
    egui::Frame::none()
        .fill(accent.gamma_multiply(0.11))
        .stroke(Stroke::new(1.0_f32, accent.gamma_multiply(0.45)))
        .rounding(Rounding::same(8.0))
        .inner_margin(egui::Margin::symmetric(13.0, 9.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                draw_status_dot(ui, accent);
                ui.label(RichText::new(message).size(12.0).color(TEXT_PRIMARY));
                if let Some(lbl) = action_label {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.add(subtle_button(lbl, TEXT_PRIMARY)).clicked() {
                            on_action();
                        }
                    });
                }
            });
        });
}

fn primary_button(label: &str) -> egui::Button<'static> {
    egui::Button::new(RichText::new(label.to_string()).size(12.5).color(Color32::WHITE))
        .fill(ACCENT_BLUE)
        .stroke(Stroke::NONE)
        .rounding(Rounding::same(6.0))
        .min_size(Vec2::new(0.0, 28.0))
}

fn subtle_button(label: &str, fg: Color32) -> egui::Button<'static> {
    egui::Button::new(RichText::new(label.to_string()).size(12.0).color(fg))
        .fill(BG_HOVER)
        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
        .rounding(Rounding::same(6.0))
        .min_size(Vec2::new(0.0, 26.0))
}

fn danger_ghost_button(label: &str) -> egui::Button<'static> {
    egui::Button::new(RichText::new(label.to_string()).size(12.0).color(ACCENT_RED))
        .fill(Color32::from_rgba_unmultiplied(229, 83, 83, 18))
        .stroke(Stroke::new(
            1.0_f32,
            Color32::from_rgba_unmultiplied(229, 83, 83, 60),
        ))
        .rounding(Rounding::same(6.0))
        .min_size(Vec2::new(0.0, 26.0))
}

fn toggle_chip(ui: &mut egui::Ui, label: &str, on: &mut bool) -> bool {
    let fill = if *on {
        Color32::from_rgba_unmultiplied(74, 136, 255, 28)
    } else {
        BG_RECESSED
    };
    let stroke = if *on {
        Stroke::new(1.0_f32, ACCENT_BLUE.gamma_multiply(0.75))
    } else {
        Stroke::new(1.0_f32, BORDER_SUBTLE)
    };
    let fg = if *on { TEXT_PRIMARY } else { TEXT_MUTED };
    if ui
        .add(
            egui::Button::new(RichText::new(label).size(12.0).color(fg))
                .fill(fill)
                .stroke(stroke)
                .rounding(Rounding::same(6.0))
                .min_size(Vec2::new(0.0, 26.0)),
        )
        .clicked()
    {
        *on = !*on;
        true
    } else {
        false
    }
}

/// Smooth Fluent / macOS style pill toggle switch.
fn toggle_switch(ui: &mut egui::Ui, on: &mut bool) -> egui::Response {
    let desired_size = Vec2::new(36.0, 20.0);
    let (rect, mut response) = ui.allocate_exact_size(desired_size, Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    if ui.is_rect_visible(rect) {
        let anim = ui.ctx().animate_bool(response.id, *on);
        let painter = ui.painter();
        let radius = rect.height() * 0.5;
        let track_col = Color32::from_rgb(
            (40.0 + (ACCENT_BLUE.r() as f32 - 40.0) * anim) as u8,
            (44.0 + (ACCENT_BLUE.g() as f32 - 44.0) * anim) as u8,
            (56.0 + (ACCENT_BLUE.b() as f32 - 56.0) * anim) as u8,
        );
        let border_col = if *on {
            ACCENT_BLUE
        } else if response.hovered() {
            BORDER_STRONG
        } else {
            BORDER_SUBTLE
        };
        painter.rect(rect, Rounding::same(radius), track_col, Stroke::new(1.0_f32, border_col));

        let knob_r = radius - 3.0;
        let cx = egui::lerp((rect.left() + radius)..=(rect.right() - radius), anim);
        let center = Pos2::new(cx, rect.center().y);
        painter.circle_filled(
            center,
            knob_r,
            if *on {
                Color32::WHITE
            } else {
                Color32::from_rgb(185, 192, 205)
            },
        );
    }
    response
}

/// Recessed segmented control (macOS / Linear aesthetic).
fn segmented_control<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    current: &mut T,
    options: &[(T, &str)],
) -> bool {
    let mut changed = false;
    egui::Frame::none()
        .fill(BG_RECESSED)
        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
        .rounding(Rounding::same(7.0))
        .inner_margin(egui::Margin::same(2.0))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                for (val, label) in options {
                    let active = *current == *val;
                    let btn = egui::Button::new(
                        RichText::new(*label)
                            .size(12.0)
                            .color(if active { TEXT_PRIMARY } else { TEXT_SECONDARY }),
                    )
                    .fill(if active {
                        BG_HOVER
                    } else {
                        Color32::TRANSPARENT
                    })
                    .stroke(if active {
                        Stroke::new(1.0_f32, BORDER_STRONG)
                    } else {
                        Stroke::NONE
                    })
                    .rounding(Rounding::same(5.0))
                    .min_size(Vec2::new(0.0, 23.0));
                    if ui.add(btn).clicked() && !active {
                        *current = *val;
                        changed = true;
                    }
                }
            });
        });
    changed
}

/// Minimalist keyboard keycap badge (`[1]`, `文字`, etc.).
fn keycap_badge(ui: &mut egui::Ui, text: &str) {
    egui::Frame::none()
        .fill(BG_RECESSED)
        .stroke(Stroke::new(1.0_f32, BORDER_STRONG))
        .rounding(Rounding::same(4.0))
        .inner_margin(egui::Margin::symmetric(6.0, 2.0))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(11.0).strong().color(TEXT_SECONDARY));
        });
}

fn draw_status_dot(ui: &mut egui::Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
    ui.painter()
        .circle_filled(rect.center(), 4.5, color.gamma_multiply(0.24));
    ui.painter().circle_filled(rect.center(), 3.0, color);
}

fn sidebar_nav_item(
    ui: &mut egui::Ui,
    tab: Tab,
    active: bool,
    label: &str,
    badge: Option<&str>,
) -> bool {
    let desired = Vec2::new(ui.available_width(), 34.0);
    let (rect, resp) = ui.allocate_exact_size(desired, Sense::click());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let bg = if active {
            BG_SURFACE_ACTIVE
        } else if resp.hovered() {
            BG_SURFACE
        } else {
            Color32::TRANSPARENT
        };
        p.rect_filled(rect, Rounding::same(6.0), bg);

        if active {
            let bar = Rect::from_min_size(
                Pos2::new(rect.left() + 2.0, rect.top() + 7.0),
                Vec2::new(2.5, rect.height() - 14.0),
            );
            p.rect_filled(bar, Rounding::same(1.5), ACCENT_BLUE);
        }

        let fg = if active {
            TEXT_PRIMARY
        } else if resp.hovered() {
            Color32::from_rgb(205, 210, 220)
        } else {
            TEXT_SECONDARY
        };

        let icon_rect = Rect::from_center_size(
            Pos2::new(rect.left() + 20.0, rect.center().y),
            Vec2::splat(14.0),
        );
        draw_nav_icon(p, tab, icon_rect, if active { ACCENT_BLUE } else { fg });

        p.text(
            Pos2::new(rect.left() + 36.0, rect.center().y),
            Align2::LEFT_CENTER,
            label,
            FontId::proportional(13.0),
            fg,
        );

        if let Some(b) = badge {
            let b_col = if b == "LIVE" {
                ACCENT_GREEN
            } else if b == "NEW" {
                ACCENT_BLUE
            } else {
                TEXT_MUTED
            };
            p.text(
                Pos2::new(rect.right() - 10.0, rect.center().y),
                Align2::RIGHT_CENTER,
                b,
                FontId::proportional(10.5),
                b_col,
            );
        }
    }
    resp.clicked()
}

/// Crisp custom 1.4px minimalist line icons painted via `egui::Painter`.
fn draw_nav_icon(p: &egui::Painter, tab: Tab, r: Rect, col: Color32) {
    let s = Stroke::new(1.35_f32, col);
    match tab {
        Tab::Dashboard => {
            // Dual linked screens
            let left = Rect::from_min_max(
                Pos2::new(r.left(), r.top() + 1.0),
                Pos2::new(r.center().x + 1.0, r.bottom() - 3.0),
            );
            let right = Rect::from_min_max(
                Pos2::new(r.center().x - 1.0, r.top() + 4.0),
                Pos2::new(r.right(), r.bottom() - 1.0),
            );
            p.rect_stroke(left, Rounding::same(2.0), s);
            p.rect_filled(right, Rounding::same(2.0), BG_SIDEBAR);
            p.rect_stroke(right, Rounding::same(2.0), s);
        }
        Tab::Stream => {
            // Rounded monitor with play triangle
            let frame = Rect::from_min_max(
                Pos2::new(r.left(), r.top() + 1.5),
                Pos2::new(r.right(), r.bottom() - 1.5),
            );
            p.rect_stroke(frame, Rounding::same(2.5), s);
            let cx = r.center().x;
            let cy = r.center().y;
            p.add(egui::Shape::convex_polygon(
                vec![
                    Pos2::new(cx - 2.0, cy - 3.0),
                    Pos2::new(cx + 3.0, cy),
                    Pos2::new(cx - 2.0, cy + 3.0),
                ],
                col,
                Stroke::NONE,
            ));
        }
        Tab::ClipboardFiles => {
            // Clean layered clipboard sheet
            let sheet = Rect::from_min_max(
                Pos2::new(r.left() + 2.0, r.top() + 2.0),
                Pos2::new(r.right() - 2.0, r.bottom()),
            );
            p.rect_stroke(sheet, Rounding::same(2.0), s);
            p.line_segment(
                [
                    Pos2::new(r.left() + 4.5, r.top() + 1.0),
                    Pos2::new(r.right() - 4.5, r.top() + 1.0),
                ],
                Stroke::new(2.0_f32, col),
            );
            p.line_segment(
                [
                    Pos2::new(r.left() + 4.5, r.center().y + 0.5),
                    Pos2::new(r.right() - 4.5, r.center().y + 0.5),
                ],
                Stroke::new(1.1_f32, col),
            );
            p.line_segment(
                [
                    Pos2::new(r.left() + 4.5, r.center().y + 3.5),
                    Pos2::new(r.right() - 6.0, r.center().y + 3.5),
                ],
                Stroke::new(1.1_f32, col),
            );
        }
        Tab::Hotkeys => {
            // Minimalist keyboard keycap / command glyph
            let outer = r.shrink(0.5);
            p.rect_stroke(outer, Rounding::same(2.5), s);
            let y1 = r.center().y - 1.8;
            let y2 = r.center().y + 2.2;
            p.line_segment([Pos2::new(r.left() + 3.0, y1), Pos2::new(r.left() + 5.0, y1)], s);
            p.line_segment([Pos2::new(r.center().x - 1.0, y1), Pos2::new(r.center().x + 1.0, y1)], s);
            p.line_segment([Pos2::new(r.right() - 5.0, y1), Pos2::new(r.right() - 3.0, y1)], s);
            p.line_segment([Pos2::new(r.left() + 3.5, y2), Pos2::new(r.right() - 3.5, y2)], s);
        }
        Tab::NetworkOsd => {
            // Minimalist sliders (2 horizontal tracks with dots)
            let y1 = r.top() + 4.0;
            let y2 = r.bottom() - 4.0;
            p.line_segment([Pos2::new(r.left() + 1.0, y1), Pos2::new(r.right() - 1.0, y1)], s);
            p.circle_filled(Pos2::new(r.left() + 5.0, y1), 2.3, col);
            p.line_segment([Pos2::new(r.left() + 1.0, y2), Pos2::new(r.right() - 1.0, y2)], s);
            p.circle_filled(Pos2::new(r.right() - 5.0, y2), 2.3, col);
        }
    }
}

/// Interactive miniature monitor diagram where clicking Top/Bottom/Left/Right edge bars toggles them.
fn interactive_edge_bezel(ui: &mut egui::Ui, es: &mut EdgeSwitchConfig) -> bool {
    let size = Vec2::new(146.0, 92.0);
    let (outer, _) = ui.allocate_exact_size(size, Sense::hover());
    let mut changed = false;

    let bezel = outer.shrink2(Vec2::new(14.0, 12.0));
    let p = ui.painter();

    // Monitor body & subtle stand
    p.rect(
        bezel,
        Rounding::same(6.0),
        BG_RECESSED,
        Stroke::new(1.0_f32, BORDER_STRONG),
    );
    p.line_segment(
        [
            Pos2::new(bezel.center().x - 14.0, outer.bottom() - 2.0),
            Pos2::new(bezel.center().x + 14.0, outer.bottom() - 2.0),
        ],
        Stroke::new(2.0_f32, BORDER_STRONG),
    );
    p.text(
        bezel.center(),
        Align2::CENTER_CENTER,
        "当前屏幕",
        FontId::proportional(11.0),
        TEXT_MUTED,
    );

    let edges: [(Rect, Rect, &str, bool); 4] = [
        (
            Rect::from_center_size(Pos2::new(bezel.center().x, bezel.top()), Vec2::new(bezel.width() - 20.0, 16.0)),
            Rect::from_center_size(Pos2::new(bezel.center().x, bezel.top()), Vec2::new(bezel.width() - 26.0, 4.0)),
            "上",
            es.top,
        ),
        (
            Rect::from_center_size(Pos2::new(bezel.center().x, bezel.bottom()), Vec2::new(bezel.width() - 20.0, 16.0)),
            Rect::from_center_size(Pos2::new(bezel.center().x, bezel.bottom()), Vec2::new(bezel.width() - 26.0, 4.0)),
            "下",
            es.bottom,
        ),
        (
            Rect::from_center_size(Pos2::new(bezel.left(), bezel.center().y), Vec2::new(16.0, bezel.height() - 16.0)),
            Rect::from_center_size(Pos2::new(bezel.left(), bezel.center().y), Vec2::new(4.0, bezel.height() - 22.0)),
            "左",
            es.left,
        ),
        (
            Rect::from_center_size(Pos2::new(bezel.right(), bezel.center().y), Vec2::new(16.0, bezel.height() - 16.0)),
            Rect::from_center_size(Pos2::new(bezel.right(), bezel.center().y), Vec2::new(4.0, bezel.height() - 22.0)),
            "右",
            es.right,
        ),
    ];

    for (idx, (hit_r, bar_r, lbl, on)) in edges.into_iter().enumerate() {
        let resp = ui.interact(hit_r, ui.id().with(("edge_hit", idx)), Sense::click());
        let col = if on {
            ACCENT_BLUE
        } else if resp.hovered() {
            TEXT_SECONDARY
        } else {
            BORDER_STRONG
        };
        if on {
            p.rect_filled(bar_r.expand(2.0), Rounding::same(3.0), ACCENT_BLUE.gamma_multiply(0.25));
        }
        p.rect_filled(bar_r, Rounding::same(2.0), col);

        let lbl_pos = match idx {
            0 => Pos2::new(bezel.center().x, outer.top() + 3.0),
            1 => Pos2::new(bezel.center().x, bezel.bottom() + 8.5),
            2 => Pos2::new(outer.left() + 5.0, bezel.center().y),
            _ => Pos2::new(outer.right() - 5.0, bezel.center().y),
        };
        p.text(
            lbl_pos,
            Align2::CENTER_CENTER,
            lbl,
            FontId::proportional(10.0),
            if on { ACCENT_BLUE } else { TEXT_MUTED },
        );

        if resp.clicked() {
            match idx {
                0 => es.top = !es.top,
                1 => es.bottom = !es.bottom,
                2 => es.left = !es.left,
                _ => es.right = !es.right,
            }
            changed = true;
        }
    }

    changed
}

struct DeviceCardProps<'a> {
    slot: u8,
    name: &'a str,
    subtitle: &'a str,
    ip: &'a str,
    hotkey: &'a str,
    rtt_ms: Option<f32>,
    link_tag: Option<&'a str>,
    is_active: bool,
    is_local: bool,
    is_laptop_icon: bool,
    forwarding_kb: bool,
    forwarding_ms: bool,
    remote_paused: bool,
}

fn draw_device_glyph(p: &egui::Painter, rect: Rect, is_laptop: bool, col: Color32) {
    let s = Stroke::new(1.4_f32, col);
    if is_laptop {
        let screen = Rect::from_min_max(
            Pos2::new(rect.left() + 4.0, rect.top() + 5.0),
            Pos2::new(rect.right() - 4.0, rect.bottom() - 8.0),
        );
        p.rect_stroke(screen, Rounding::same(2.0), s);
        p.line_segment(
            [
                Pos2::new(rect.left() + 1.5, rect.bottom() - 5.5),
                Pos2::new(rect.right() - 1.5, rect.bottom() - 5.5),
            ],
            Stroke::new(1.8_f32, col),
        );
    } else {
        let screen = Rect::from_min_max(
            Pos2::new(rect.left() + 3.0, rect.top() + 4.0),
            Pos2::new(rect.right() - 3.0, rect.bottom() - 9.0),
        );
        p.rect_stroke(screen, Rounding::same(2.0), s);
        p.line_segment(
            [
                Pos2::new(rect.center().x, screen.bottom()),
                Pos2::new(rect.center().x, rect.bottom() - 5.0),
            ],
            s,
        );
        p.line_segment(
            [
                Pos2::new(rect.center().x - 5.0, rect.bottom() - 4.5),
                Pos2::new(rect.center().x + 5.0, rect.bottom() - 4.5),
            ],
            Stroke::new(1.6_f32, col),
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeviceCardAction {
    None,
    Switch,
    Stream,
    CopyIp,
}

fn render_device_card(ui: &mut egui::Ui, props: DeviceCardProps<'_>) -> DeviceCardAction {
    let accent = if props.remote_paused {
        ACCENT_AMBER
    } else if props.is_local {
        ACCENT_BLUE
    } else {
        ACCENT_GREEN
    };
    let bg = if props.is_active {
        BG_SURFACE_ACTIVE
    } else {
        BG_SURFACE
    };
    let stroke = if props.is_active {
        Stroke::new(1.4_f32, accent)
    } else {
        Stroke::new(1.0_f32, BORDER_SUBTLE)
    };

    let mut action = DeviceCardAction::None;
    let resp = egui::Frame::none()
        .fill(bg)
        .stroke(stroke)
        .rounding(Rounding::same(9.0))
        .inner_margin(egui::Margin::symmetric(14.0, 13.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());

            // Top row: Device Glyph + Name + Slot Keycap
            ui.horizontal(|ui| {
                let (icon_r, _) = ui.allocate_exact_size(Vec2::splat(28.0), Sense::hover());
                ui.painter().rect_filled(
                    icon_r,
                    Rounding::same(6.0),
                    if props.is_active {
                        accent.gamma_multiply(0.18)
                    } else {
                        BG_RECESSED
                    },
                );
                draw_device_glyph(
                    ui.painter(),
                    icon_r,
                    props.is_laptop_icon,
                    if props.is_active { accent } else { TEXT_SECONDARY },
                );

                ui.add_space(4.0);

                let name_w = (ui.available_width() - 36.0).max(80.0);
                ui.allocate_ui_with_layout(
                    Vec2::new(name_w, 0.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(props.name)
                                    .size(14.0)
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            )
                            .truncate(),
                        );
                        ui.label(RichText::new(props.subtitle).size(11.0).color(TEXT_MUTED));
                    },
                );

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    keycap_badge(ui, &format!("{}", props.slot));
                });
            });

            ui.add_space(10.0);

            // Middle row: Click-to-copy IP + Hotkey
            ui.horizontal(|ui| {
                let ip_w = (ui.available_width() - 108.0).max(80.0);
                ui.allocate_ui_with_layout(
                    Vec2::new(ip_w, 16.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        let ip_resp = ui
                            .add(
                                egui::Label::new(
                                    RichText::new(props.ip).size(11.5).color(TEXT_SECONDARY),
                                )
                                .sense(Sense::click())
                                .truncate(),
                            )
                            .on_hover_text("点击复制 IP 地址");
                        if ip_resp.clicked() {
                            action = DeviceCardAction::CopyIp;
                        }
                    },
                );
                if !props.hotkey.is_empty() && props.hotkey != "未设置" {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new(props.hotkey).size(11.0).color(TEXT_MUTED));
                    });
                }
            });

            ui.add_space(10.0);

            // Bottom row: Status/Link telemetry + Quick Stream & Switch actions
            ui.horizontal(|ui| {
                if props.is_active {
                    draw_status_dot(ui, accent);
                    ui.label(RichText::new("当前操控").size(12.0).strong().color(accent));
                } else if props.is_local && (props.forwarding_kb || props.forwarding_ms) {
                    draw_status_dot(ui, ACCENT_GREEN);
                    let flow = match (props.forwarding_kb, props.forwarding_ms) {
                        (true, true) => "转发键鼠中",
                        (true, false) => "转发键盘中",
                        (false, true) => "转发鼠标中",
                        _ => "",
                    };
                    ui.label(RichText::new(flow).size(12.0).color(ACCENT_GREEN));
                } else if let Some(tag) = props.link_tag {
                    let tag_col = if props.remote_paused {
                        ACCENT_AMBER
                    } else {
                        TEXT_MUTED
                    };
                    ui.label(RichText::new(tag).size(11.5).color(tag_col));
                } else {
                    ui.label(RichText::new("待机").size(11.5).color(TEXT_MUTED));
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if !props.is_active {
                        if ui.add(subtle_button("切换", TEXT_PRIMARY)).clicked() {
                            action = DeviceCardAction::Switch;
                        }
                    }
                    if !props.is_local {
                        if ui
                            .add(subtle_button("串流", TEXT_SECONDARY))
                            .on_hover_text("一键观看对方低延迟画面串流")
                            .clicked()
                        {
                            action = DeviceCardAction::Stream;
                        }
                    }
                    if let Some(rtt) = props.rtt_ms {
                        let rtt_txt = if rtt <= 0.01 {
                            "测速中".to_string()
                        } else {
                            format!("{:.1} ms", rtt)
                        };
                        ui.label(RichText::new(rtt_txt).size(11.5).color(TEXT_MUTED));
                    }
                });
            });
        })
        .response;

    if action != DeviceCardAction::None {
        action
    } else if resp.interact(Sense::click()).clicked() {
        DeviceCardAction::Switch
    } else {
        DeviceCardAction::None
    }
}

fn render_waiting_peer_card(ui: &mut egui::Ui, group_code: &str) {
    egui::Frame::none()
        .fill(BG_RECESSED)
        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
        .rounding(Rounding::same(9.0))
        .inner_margin(egui::Margin::symmetric(14.0, 14.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                draw_status_dot(ui, TEXT_MUTED);
                ui.label(
                    RichText::new("正在搜索局域网设备...")
                        .size(13.5)
                        .strong()
                        .color(TEXT_SECONDARY),
                );
            });
            ui.add_space(8.0);
            ui.label(
                RichText::new(format!(
                    "在另一台电脑运行 PCLink 并保持同一局域网与配对口令（{}），即可自动完成连接。",
                    group_code
                ))
                .size(11.5)
                .color(TEXT_MUTED),
            );
            ui.add_space(6.0);
            ui.label(
                RichText::new("若被企业防火墙拦截广播，请在下方输入对方 IP 直连。")
                    .size(11.0)
                    .color(TEXT_MUTED),
            );
        });
}

fn render_transfer_progress_card(ui: &mut egui::Ui, prog: &crate::state::TransferProgress) {
    let frac = (prog.done_bytes as f32 / prog.total_bytes.max(1) as f32).clamp(0.0, 1.0);
    let action = if prog.is_sending { "发送至" } else { "接收自" };
    egui::Frame::none()
        .fill(BG_SURFACE)
        .stroke(Stroke::new(1.0_f32, ACCENT_BLUE.gamma_multiply(0.6)))
        .rounding(Rounding::same(8.0))
        .inner_margin(egui::Margin::symmetric(14.0, 11.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("{} {}  ·  {}", action, prog.peer_name, prog.summary))
                        .size(12.5)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!(
                            "{} / {}  ·  {:.1} MB/s",
                            transfer::format_bytes(prog.done_bytes),
                            transfer::format_bytes(prog.total_bytes),
                            prog.speed_mbps
                        ))
                        .size(11.5)
                        .color(TEXT_SECONDARY),
                    );
                });
            });
            ui.add_space(7.0);
            ui.add(
                egui::ProgressBar::new(frac)
                    .desired_height(6.0)
                    .fill(ACCENT_BLUE),
            );
        });
}

fn install_chinese_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let candidates = [
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\msyhbd.ttc",
        r"C:\Windows\Fonts\simhei.ttf",
        r"C:\Windows\Fonts\simsun.ttc",
    ];
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert("cn_ui".to_owned(), FontData::from_owned(bytes));
            fonts
                .families
                .entry(FontFamily::Proportional)
                .or_default()
                .insert(0, "cn_ui".to_owned());
            fonts
                .families
                .entry(FontFamily::Monospace)
                .or_default()
                .push("cn_ui".to_owned());
            break;
        }
    }
    ctx.set_fonts(fonts);
}

fn apply_graphite_theme(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = Vec2::new(8.0, 6.0);
    style.spacing.button_padding = Vec2::new(10.0, 5.0);
    style.spacing.slider_width = 165.0;
    style.visuals = egui::Visuals::dark();
    style.visuals.window_fill = BG_CANVAS;
    style.visuals.panel_fill = BG_CANVAS;
    style.visuals.extreme_bg_color = BG_RECESSED;
    style.visuals.faint_bg_color = BG_SURFACE;
    style.visuals.override_text_color = Some(TEXT_PRIMARY);
    style.visuals.selection.bg_fill = ACCENT_BLUE;
    style.visuals.selection.stroke = Stroke::new(1.0_f32, Color32::WHITE);
    style.visuals.widgets.noninteractive.bg_fill = BG_SURFACE;
    style.visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    style.visuals.widgets.noninteractive.rounding = Rounding::same(6.0);
    style.visuals.widgets.inactive.bg_fill = BG_HOVER;
    style.visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    style.visuals.widgets.inactive.rounding = Rounding::same(6.0);
    style.visuals.widgets.hovered.bg_fill = Color32::from_rgb(40, 45, 58);
    style.visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, BORDER_STRONG);
    style.visuals.widgets.hovered.rounding = Rounding::same(6.0);
    style.visuals.widgets.active.bg_fill = ACCENT_BLUE;
    style.visuals.widgets.active.rounding = Rounding::same(6.0);
    ctx.set_style(style);
}
