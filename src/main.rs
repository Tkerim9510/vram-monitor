#![cfg_attr(not(test), windows_subsystem = "windows")]

mod app;
mod monitor;
mod platform;
mod win_gpu;

use eframe::egui;
use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MessageBoxW};
use windows::core::PCWSTR;

fn main() {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("VRAM Monitor")
            .with_app_id("vram-monitor")
            .with_inner_size([380.0, 420.0])
            .with_min_inner_size([380.0, 420.0])
            .with_max_inner_size([380.0, 420.0])
            .with_resizable(false),
        renderer: eframe::Renderer::Glow,
        centered: true,
        ..Default::default()
    };

    if let Err(error) = eframe::run_native(
        "VRAM Monitor",
        options,
        Box::new(|cc| Ok(Box::new(app::VramApp::new(cc)))),
    ) {
        show_fatal_error(&format!(
            "VRAM Monitor could not start.\n\n{error}\n\nAn OpenGL 3.3 capable graphics driver is required."
        ));
    }
}

fn show_fatal_error(message: &str) {
    let text: Vec<u16> = message.encode_utf16().chain(std::iter::once(0)).collect();
    let caption: Vec<u16> = "VRAM Monitor"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            PCWSTR(caption.as_ptr()),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
        );
    }
}
