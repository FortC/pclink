#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod clipboard;
mod config;
mod input;
mod network;
mod osd;
mod protocol;
mod state;
mod stream;
mod sysutil;
mod transfer;
mod tray;
mod ui;
mod updater;

use crate::config::AppConfig;
use crate::network::NetworkEngine;
use crate::state::AppState;
use crate::tray::TrayCommand;
use crossbeam_channel::bounded;
use eframe::egui;
use std::sync::Arc;

fn main() -> eframe::Result<()> {
    // Handle staged self-updater mode BEFORE single-instance locking or starting any hooks/UI.
    if let Some(exit_code) = updater::maybe_handle_cli_update_mode() {
        std::process::exit(exit_code);
    }

    // Global failsafe panic hook: if ANY thread ever panics, immediately unhook mouse/keyboard,
    // restore local cursor, and remove tray icon so user's PC mouse is NEVER left stuck!
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        input::capture::shutdown_input_engine();
        tray::shutdown_system_tray();
        sysutil::disable_high_res_timer();
        default_hook(info);
    }));

    let log_dir = dirs::config_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("PCLink");
    let _ = std::fs::create_dir_all(&log_dir);
    let log_path = log_dir.join("pclink.log");
    if let Ok(file) = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&log_path)
    {
        let _ = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(file))
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
            )
            .try_init();
    } else {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
            )
            .try_init();
    }
    tracing::info!(
        "PCLink v{} starting (elevated={}, config={})",
        env!("CARGO_PKG_VERSION"),
        sysutil::is_elevated(),
        AppConfig::config_path().display()
    );

    // Single-instance guard: if already running (even minimized in tray), wake it up and exit.
    // `--allow-relaunch` waits briefly for the old instance to exit during UAC elevation relaunch.
    let allow_relaunch = std::env::args().any(|a| a == "--allow-relaunch");
    let _instance_guard = {
        let mut acquired = sysutil::try_acquire_single_instance();
        if acquired.is_none() && allow_relaunch {
            for _ in 0..20 {
                std::thread::sleep(std::time::Duration::from_millis(100));
                acquired = sysutil::try_acquire_single_instance();
                if acquired.is_some() {
                    break;
                }
            }
        }
        match acquired {
            Some(g) => g,
            None => {
                sysutil::notify_existing_instance();
                return Ok(());
            }
        }
    };

    // Set explicit Windows AppUserModelID so taskbar & shortcuts always show our Easy PL icon
    sysutil::set_app_user_model_id();

    // Boost Windows timer precision to 1ms for ultra-low-latency UDP coalescing & smooth OSD
    sysutil::enable_high_res_timer();

    let cfg = AppConfig::load();
    let cli_minimized = std::env::args().any(|a| a == "--minimized");
    let start_minimized = cfg.start_minimized || cli_minimized;
    let state = AppState::new(cfg);
    if start_minimized {
        state
            .ui_visible
            .store(false, std::sync::atomic::Ordering::Release);
    }

    // Start floating Win32 OSD overlay (supports switch alerts & edge-dwell progress bar)
    osd::start_osd_overlay(Arc::clone(&state));

    // Start dual-path LAN network engine (shared UDP 45680 hole-punching + auto TCP fallback)
    let (net_engine, mouse_sender) = NetworkEngine::start(Arc::clone(&state));

    // Start Win32 Raw Input + LL Keyboard/Mouse hook capture engine
    input::capture::start_input_engine(Arc::clone(&state), mouse_sender);

    // Start lightweight 30Hz Screen-Edge Dwell switcher (Top/Bottom/Left/Right configurable)
    input::edge::start_edge_switch_monitor(Arc::clone(&state));

    // Start dedicated sideband bulk transfer channel (TCP 45681) & Win32 clipboard monitor
    let transfer_engine = transfer::TransferEngine::start(Arc::clone(&state));
    clipboard::start_clipboard_monitor(Arc::clone(&state), Arc::clone(&transfer_engine));

    // Start on-demand low-latency game/desktop streaming engine (TCP 45682)
    let stream_engine = stream::StreamEngine::start(Arc::clone(&state));

    // Start background gray-rollout incremental updater (read-only HTTPS)
    let update_engine = updater::UpdateEngine::start(Arc::clone(&state));

    // Start native Win32 system tray
    let (tray_tx, tray_rx) = bounded::<TrayCommand>(8);
    tray::start_system_tray(Arc::clone(&state), tray_tx);

    // Register guaranteed clean shutdown callback (works even when window is hidden in tray!)
    {
        let st_exit = Arc::clone(&state);
        let stream_exit = Arc::clone(&stream_engine);
        state.set_shutdown_callback(Box::new(move || {
            stream_exit.stop_viewing();
            stream_exit.stop_hosting();
            st_exit.send_release_all_to_peers();
            input::capture::shutdown_input_engine();
            tray::shutdown_system_tray();
            sysutil::disable_high_res_timer();
            std::process::exit(0);
        }));
    }

    // Window & taskbar icon from Easy-series PL master logo (64x64 RGBA)
    let icon_rgba = tray::app_icon_rgba_64();
    let icon_data = Arc::new(egui::IconData {
        rgba: icon_rgba,
        width: tray::APP_ICON_SIZE as u32,
        height: tray::APP_ICON_SIZE as u32,
    });

    let mut viewport = egui::ViewportBuilder::default()
        .with_title("PCLink")
        .with_inner_size([920.0, 640.0])
        .with_min_inner_size([780.0, 540.0])
        .with_icon(icon_data)
        .with_visible(!start_minimized);
    if start_minimized {
        // Place off-screen and inactive so eframe 0.29's unconditional Frame-1 `set_visible(true)`
        // never flashes on desktop or steals focus before our Frame-1 `Visible(false)` hides it.
        viewport = viewport
            .with_position([-32000.0, -32000.0])
            .with_active(false);
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    let state_ui = Arc::clone(&state);
    let net_ui = Arc::clone(&net_engine);
    let transfer_ui = Arc::clone(&transfer_engine);
    let stream_ui = Arc::clone(&stream_engine);
    let updater_ui = Arc::clone(&update_engine);

    let res = eframe::run_native(
        "PCLink",
        options,
        Box::new(move |cc| {
            Ok(Box::new(ui::PcLinkUi::new(
                cc,
                state_ui,
                net_ui,
                transfer_ui,
                stream_ui,
                updater_ui,
                tray_rx,
            )))
        }),
    );

    stream_engine.stop_viewing();
    stream_engine.stop_hosting();

    state.send_release_all_to_peers();
    state.broadcast_tcp(protocol::TcpMessage::Goodbye);
    std::thread::sleep(std::time::Duration::from_millis(35));
    input::capture::shutdown_input_engine();
    tray::shutdown_system_tray();
    sysutil::disable_high_res_timer();
    res
}
