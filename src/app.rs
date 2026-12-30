//! egui user interface.

use eframe::egui::text::{LayoutJob, TextFormat, TextWrapping};
use eframe::egui::{
    self, Align, Color32, CornerRadius, FontId, Frame, Id, Label, Layout, Margin, RichText,
    ScrollArea, Sense, Stroke, TextStyle, Ui, UiBuilder, Vec2, ViewportCommand,
};

use crate::monitor::{
    self, Monitor, PerProcessSource, ProcessRow, Snapshot, is_critical_process, is_hog, usage_ratio,
};
use crate::platform::{self, KillError};

const BG: Color32 = Color32::from_rgb(15, 18, 24);
const CARD: Color32 = Color32::from_rgb(25, 30, 39);
const CARD_BORDER: Color32 = Color32::from_rgb(43, 52, 67);
const TRACK: Color32 = Color32::from_rgb(42, 50, 64);
const TEXT: Color32 = Color32::from_rgb(233, 238, 246);
const MUTED: Color32 = Color32::from_rgb(143, 155, 173);
const ACCENT: Color32 = Color32::from_rgb(88, 166, 255);
const GREEN: Color32 = Color32::from_rgb(76, 201, 125);
const AMBER: Color32 = Color32::from_rgb(243, 181, 74);
const RED: Color32 = Color32::from_rgb(245, 102, 102);
const HOG_TEXT: Color32 = Color32::from_rgb(252, 199, 112);
const DANGER_TEXT: Color32 = Color32::from_rgb(255, 166, 166);
const DANGER_BG: Color32 = Color32::from_rgb(56, 33, 39);
const DANGER_BORDER: Color32 = Color32::from_rgb(95, 49, 60);
const DANGER_HOVER_BG: Color32 = Color32::from_rgb(83, 42, 50);
const DANGER_HOVER_BORDER: Color32 = Color32::from_rgb(158, 73, 84);
const DANGER_ACTIVE_BG: Color32 = Color32::from_rgb(104, 47, 56);
const DANGER_ACTIVE_BORDER: Color32 = Color32::from_rgb(188, 86, 96);

const ROW_NAME_W: f32 = 210.0;
const ROW_VRAM_W: f32 = 66.0;
const ROW_KILL_W: f32 = 46.0;

pub struct VramApp {
    monitor: Monitor,
    snapshot: Option<Snapshot>,
    always_on_top: bool,
    start_with_windows: bool,
    hogs_only: bool,
    pending_kill: Option<KillRequest>,
    status: Option<StatusMessage>,
}

struct KillRequest {
    targets: Vec<ProcessRow>,
    batch: bool,
}

struct StatusMessage {
    text: String,
    detail: String,
    kind: StatusKind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StatusKind {
    Success,
    Error,
}

impl StatusMessage {
    fn success(text: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            detail: detail.into(),
            kind: StatusKind::Success,
        }
    }

    fn error(text: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            detail: detail.into(),
            kind: StatusKind::Error,
        }
    }
}

#[derive(Default)]
struct UiActions {
    always_on_top: Option<bool>,
    start_with_windows: Option<bool>,
    hogs_only: Option<bool>,
    kill_row: Option<(ProcessRow, bool)>,
    kill_hogs: Option<Vec<ProcessRow>>,
}

struct FooterLine {
    text: String,
    color: Color32,
    detail: String,
}

impl VramApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        configure_style(&cc.egui_ctx);

        let monitor = Monitor::spawn(cc.egui_ctx.clone());
        let (start_with_windows, status) = match platform::autostart_enabled() {
            Ok(enabled) => (enabled, None),
            Err(error) => (
                false,
                Some(StatusMessage::error(
                    "Could not read Windows startup setting",
                    error,
                )),
            ),
        };

        Self {
            monitor,
            snapshot: None,
            always_on_top: false,
            start_with_windows,
            hogs_only: false,
            pending_kill: None,
            status,
        }
    }

    fn execute_kill(&mut self, targets: Vec<ProcessRow>, batch: bool) {
        if targets.is_empty() {
            return;
        }

        if !batch {
            let row = &targets[0];
            match platform::terminate_verified(row.pid, row.start_time) {
                Ok(()) => {
                    self.monitor.request_refresh();
                    self.status = Some(StatusMessage::success(
                        format!("Killed {} ({})", row.name, row.pid),
                        format!("Terminated {} (PID {})", row.name, row.pid),
                    ));
                }
                Err(error) => {
                    self.status = Some(StatusMessage::error(
                        format!("Could not kill {}: {error}", row.name),
                        failure_detail(row, &error),
                    ));
                }
            }
            return;
        }

        let total = targets.len();
        let mut succeeded = 0usize;
        let mut failures: Vec<String> = Vec::new();
        let mut first_failure: Option<(String, KillError)> = None;

        for row in &targets {
            match platform::terminate_verified(row.pid, row.start_time) {
                Ok(()) => succeeded += 1,
                Err(error) => {
                    failures.push(failure_detail(row, &error));
                    if first_failure.is_none() {
                        first_failure = Some((row.name.clone(), error));
                    }
                }
            }
        }

        if succeeded > 0 {
            self.monitor.request_refresh();
        }

        if succeeded == total {
            self.status = Some(StatusMessage::success(
                if total == 1 {
                    "Killed 1 background process".to_string()
                } else {
                    format!("Killed {total} background processes")
                },
                targets
                    .iter()
                    .map(|row| format!("{} (PID {})", row.name, row.pid))
                    .collect::<Vec<_>>()
                    .join("\n"),
            ));
        } else {
            let (name, error) = first_failure.expect("a failed batch has a first failure");
            let text = if succeeded > 0 {
                format!("Killed {succeeded}/{total} · {name}: {error}")
            } else if total == 1 {
                format!("Could not kill {name}: {error}")
            } else {
                format!("Killed 0/{total} · {name}: {error}")
            };
            self.status = Some(StatusMessage::error(text, failures.join("\n")));
        }
    }

    fn show_confirm_modal(&mut self, ctx: &egui::Context) {
        let Some(request) = self.pending_kill.take() else {
            return;
        };

        let mut confirmed = false;
        let mut cancelled = false;
        let total = request.targets.len();

        let modal = egui::Modal::new(Id::unique("kill_confirmation"))
            .frame(
                Frame::new()
                    .fill(CARD)
                    .stroke(Stroke::new(1.0, CARD_BORDER))
                    .corner_radius(12)
                    .inner_margin(14),
            )
            .show(ctx, |ui| {
                ui.set_width(300.0);
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 8.0);

                if request.batch {
                    ui.label(
                        RichText::new("Kill background hogs?")
                            .size(16.0)
                            .strong()
                            .color(TEXT),
                    );

                    let any_vram = request.targets.iter().any(|row| row.vram_bytes.is_some());
                    let total_vram: u64 = request
                        .targets
                        .iter()
                        .filter_map(|row| row.vram_bytes)
                        .sum();
                    let summary = if any_vram {
                        format!(
                            "{total} processes · {} total VRAM",
                            monitor::format_vram_short(Some(total_vram))
                        )
                    } else {
                        format!("{total} processes")
                    };
                    ui.label(RichText::new(summary).size(12.0).color(MUTED));

                    Frame::new()
                        .fill(BG)
                        .corner_radius(6)
                        .inner_margin(8)
                        .show(ui, |ui| {
                            ScrollArea::vertical()
                                .id_salt("confirm_targets")
                                .max_height(126.0)
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    ui.spacing_mut().item_spacing.y = 3.0;
                                    for row in &request.targets {
                                        ui.horizontal(|ui| {
                                            let row_width = ui.available_width();
                                            let vram = monitor::format_vram_short(row.vram_bytes);
                                            labeled_cell(
                                                ui,
                                                Vec2::new((row_width - 64.0).max(60.0), 16.0),
                                                Label::new(
                                                    RichText::new(format!(
                                                        "{}  ·  {}",
                                                        row.name, row.pid
                                                    ))
                                                    .size(12.0)
                                                    .color(TEXT),
                                                )
                                                .truncate(),
                                                Align::LEFT,
                                            );
                                            ui.with_layout(
                                                Layout::right_to_left(Align::Center),
                                                |ui| {
                                                    ui.label(
                                                        RichText::new(vram)
                                                            .font(FontId::monospace(11.0))
                                                            .color(MUTED),
                                                    );
                                                },
                                            );
                                        });
                                    }
                                });
                        });

                    ui.label(
                        RichText::new(
                            "This forcefully ends every matching process. Unsaved work in those apps will be lost.",
                        )
                        .size(11.5)
                        .color(AMBER),
                    );
                } else {
                    let row = &request.targets[0];
                    ui.label(
                        RichText::new("Kill process?")
                            .size(16.0)
                            .strong()
                            .color(TEXT),
                    );
                    ui.label(
                        RichText::new(format!("{}  (PID {})", row.name, row.pid))
                            .size(13.5)
                            .color(TEXT),
                    );
                    ui.label(
                        RichText::new(format!(
                            "VRAM: {}",
                            monitor::format_vram_short(row.vram_bytes)
                        ))
                        .size(12.0)
                        .color(MUTED),
                    );
                    if is_critical_process(&row.name) {
                        ui.label(
                            RichText::new(
                                "Critical Windows process. Terminating it can freeze or destabilize Windows.",
                            )
                            .size(11.5)
                            .color(RED),
                        );
                    }
                    ui.label(
                        RichText::new(
                            "This forcefully ends the process. Unsaved work in this app will be lost.",
                        )
                        .size(11.5)
                        .color(AMBER),
                    );
                }

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if ui
                        .add(
                            egui::Button::new(RichText::new("Cancel").size(12.5))
                                .min_size(Vec2::new(84.0, 26.0))
                                .corner_radius(6),
                        )
                        .clicked()
                    {
                        cancelled = true;
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let label = if request.batch {
                            format!("Kill all ({total})")
                        } else {
                            "Kill process".to_string()
                        };
                        let width = if request.batch { 108.0 } else { 104.0 };
                        if danger_button(ui, &label, Vec2::new(width, 26.0), 12.5).clicked() {
                            confirmed = true;
                        }
                    });
                });
            });

        let dismissed = modal.should_close();
        if confirmed && !cancelled {
            self.execute_kill(request.targets, request.batch);
        } else if !cancelled && !dismissed {
            self.pending_kill = Some(request);
        }
    }
}

/// Shift+click skips the confirmation dialog for ordinary processes only;
/// critical Windows processes always require confirmation.
fn confirmation_required(name: &str, shift_clicked: bool) -> bool {
    !shift_clicked || is_critical_process(name)
}

fn failure_detail(row: &ProcessRow, error: &KillError) -> String {
    let hint = match error {
        KillError::Open(5) | KillError::Terminate(5) => {
            " The process may be elevated or protected; try running VRAM Monitor as administrator."
        }
        _ => "",
    };
    format!(
        "Failed to terminate {} (PID {}): {error}.{hint}",
        row.name, row.pid
    )
}

impl eframe::App for VramApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if let Some(snapshot) = self.monitor.take_latest() {
            self.snapshot = Some(snapshot);
        }
        // The worker also requests a repaint as soon as a snapshot is ready;
        // this timer keeps relative timestamps alive if the worker is delayed.
        ctx.request_repaint_after(monitor::POLL_INTERVAL);
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let snapshot = self.snapshot.clone();
        let shift = ui.input(|input| input.modifiers.shift);

        let mut actions = UiActions::default();
        let mut always_on_top = self.always_on_top;
        let mut start_with_windows = self.start_with_windows;
        let mut hogs_only = self.hogs_only;

        let default_footer = default_footer(snapshot.as_ref());
        let status_footer = self.status.as_ref().map(|status| FooterLine {
            text: status.text.clone(),
            color: match status.kind {
                StatusKind::Success => GREEN,
                StatusKind::Error => RED,
            },
            detail: status.detail.clone(),
        });

        Frame::new().fill(BG).inner_margin(12).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.set_min_height(ui.available_height());
            ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);

            draw_header(ui, snapshot.as_ref());

            ui.horizontal(|ui| {
                if ui
                    .checkbox(
                        &mut always_on_top,
                        RichText::new("Always on top").size(12.5),
                    )
                    .changed()
                {
                    actions.always_on_top = Some(always_on_top);
                }
                ui.add_space(8.0);
                if ui
                    .checkbox(
                        &mut start_with_windows,
                        RichText::new("Start with Windows").size(12.5),
                    )
                    .changed()
                {
                    actions.start_with_windows = Some(start_with_windows);
                }
            });

            let (separator, _) =
                ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
            ui.painter().rect_filled(separator, 0, CARD_BORDER);

            draw_process_header(ui, snapshot.as_ref(), &mut hogs_only, &mut actions);

            let list_height = draw_hogs_button(ui, snapshot.as_ref(), &mut actions);

            let footer_height = 24.0;
            let available = ui.available_height();
            let scroll_height = (available - footer_height - 6.0).max(list_height.min(120.0));

            let (scroll_rect, _) = ui.allocate_exact_size(
                Vec2::new(ui.available_width(), scroll_height),
                Sense::hover(),
            );
            let mut scroll_ui = ui.new_child(
                UiBuilder::new()
                    .max_rect(scroll_rect)
                    .layout(Layout::top_down(Align::LEFT)),
            );
            ScrollArea::vertical()
                .id_salt("process_scroll")
                .auto_shrink([false, false])
                .show(&mut scroll_ui, |ui| {
                    draw_process_list(ui, snapshot.as_ref(), hogs_only, shift, &mut actions);
                });

            let footer = status_footer.as_ref().unwrap_or(&default_footer);
            let footer_response = labeled_cell(
                ui,
                Vec2::new(ui.available_width(), 16.0),
                Label::new(RichText::new(&footer.text).size(11.0).color(footer.color)).truncate(),
                Align::LEFT,
            );
            if !footer.detail.is_empty() {
                footer_response.on_hover_text(&footer.detail);
            }
        });

        if let Some(enabled) = actions.always_on_top
            && enabled != self.always_on_top
        {
            self.always_on_top = enabled;
            ctx.send_viewport_cmd(ViewportCommand::WindowLevel(if enabled {
                egui::WindowLevel::AlwaysOnTop
            } else {
                egui::WindowLevel::Normal
            }));
        }

        if let Some(enabled) = actions.start_with_windows
            && enabled != self.start_with_windows
        {
            match platform::set_autostart(enabled) {
                Ok(()) => {
                    self.start_with_windows = enabled;
                    let text = if enabled {
                        "Start with Windows enabled"
                    } else {
                        "Start with Windows disabled"
                    };
                    self.status = Some(StatusMessage::success(
                        text,
                        r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run\VramMonitor",
                    ));
                }
                Err(error) => {
                    self.status = Some(StatusMessage::error(
                        "Could not update Windows startup setting",
                        error,
                    ));
                }
            }
        }

        if let Some(enabled) = actions.hogs_only {
            self.hogs_only = enabled;
        }

        if let Some((row, shift_clicked)) = actions.kill_row {
            if !confirmation_required(&row.name, shift_clicked) {
                self.execute_kill(vec![row], false);
            } else {
                self.pending_kill = Some(KillRequest {
                    targets: vec![row],
                    batch: false,
                });
            }
        }

        if let Some(hogs) = actions.kill_hogs
            && !hogs.is_empty()
        {
            self.pending_kill = Some(KillRequest {
                targets: hogs,
                batch: true,
            });
        }

        self.show_confirm_modal(&ctx);
    }
}

fn configure_style(ctx: &egui::Context) {
    ctx.set_theme(egui::ThemePreference::Dark);
    let mut style = (*ctx.style_of(egui::Theme::Dark)).clone();

    let mut visuals = egui::Visuals::dark();
    visuals.override_text_color = Some(TEXT);
    visuals.weak_text_color = Some(MUTED);
    visuals.panel_fill = BG;
    visuals.window_fill = CARD;
    visuals.window_stroke = Stroke::new(1.0, CARD_BORDER);
    visuals.window_corner_radius = CornerRadius::same(12);
    visuals.faint_bg_color = CARD;
    visuals.extreme_bg_color = BG;
    visuals.hyperlink_color = ACCENT;
    visuals.selection.bg_fill = Color32::from_rgb(52, 103, 173);
    visuals.selection.stroke = Stroke::new(1.0, Color32::WHITE);

    visuals.widgets.noninteractive.bg_fill = CARD;
    visuals.widgets.noninteractive.weak_bg_fill = CARD;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, CARD_BORDER);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(6);

    visuals.widgets.inactive.bg_fill = Color32::from_rgb(50, 61, 80);
    visuals.widgets.inactive.weak_bg_fill = Color32::from_rgb(34, 42, 55);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(58, 70, 89));
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(6);

    visuals.widgets.hovered.bg_fill = Color32::from_rgb(60, 74, 97);
    visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(45, 56, 74);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(89, 108, 138));
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(6);

    visuals.widgets.active.bg_fill = Color32::from_rgb(74, 127, 199);
    visuals.widgets.active.weak_bg_fill = Color32::from_rgb(55, 70, 94);
    visuals.widgets.active.bg_stroke = Stroke::new(1.0, ACCENT);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.widgets.active.corner_radius = CornerRadius::same(6);

    style.visuals = visuals;
    style.spacing.item_spacing = Vec2::new(8.0, 6.0);
    style.spacing.button_padding = Vec2::new(8.0, 3.0);
    style.spacing.window_margin = Margin::same(0);
    style.text_styles = [
        (TextStyle::Body, FontId::proportional(13.0)),
        (TextStyle::Button, FontId::proportional(12.5)),
        (TextStyle::Small, FontId::proportional(11.0)),
        (TextStyle::Heading, FontId::proportional(16.0)),
        (TextStyle::Monospace, FontId::monospace(12.0)),
    ]
    .into();

    ctx.set_style_of(egui::Theme::Dark, style.clone());
    ctx.set_style_of(egui::Theme::Light, style);
}

fn usage_color(ratio: f32) -> Color32 {
    if ratio < 0.60 {
        GREEN
    } else if ratio <= 0.85 {
        AMBER
    } else {
        RED
    }
}

fn draw_header(ui: &mut Ui, snapshot: Option<&Snapshot>) {
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0, CARD_BORDER))
        .corner_radius(10)
        .inner_margin(10)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 5.0);

            let name = snapshot
                .and_then(|snapshot| snapshot.gpu_name.as_deref())
                .unwrap_or("NVIDIA GPU");
            let width = ui.available_width();
            labeled_cell(
                ui,
                Vec2::new(width, 18.0),
                Label::new(RichText::new(name).size(14.0).strong().color(TEXT)).truncate(),
                Align::LEFT,
            );

            let totals =
                snapshot.and_then(
                    |snapshot| match (snapshot.used_bytes, snapshot.total_bytes) {
                        (Some(used), Some(total)) => Some((used, total)),
                        _ => None,
                    },
                );
            let ratio = totals.map(|(used, total)| usage_ratio(used, total));
            let usage_text = totals
                .map(|(used, total)| monitor::format_usage(used, total))
                .unwrap_or_else(|| "— / — GiB".to_string());
            let percent_text = ratio
                .map(|ratio| format!("{:.0}%", ratio * 100.0))
                .unwrap_or_else(|| "—".to_string());
            let percent_color = ratio.map(usage_color).unwrap_or(MUTED);

            ui.horizontal(|ui| {
                ui.label(RichText::new(usage_text).size(16.0).strong().color(TEXT));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(percent_text)
                            .size(13.0)
                            .strong()
                            .color(percent_color),
                    );
                });
            });

            let width = ui.available_width();
            let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 8.0), Sense::hover());
            let painter = ui.painter();
            painter.rect_filled(rect, 4, TRACK);
            if let Some(ratio) = ratio {
                let fill_width = rect.width() * ratio;
                if fill_width > 0.0 {
                    let fill = egui::Rect::from_min_size(
                        rect.min,
                        Vec2::new(fill_width.clamp(4.0, rect.width()), rect.height()),
                    );
                    painter.rect_filled(fill, 4, usage_color(ratio));
                }
            }
        });
}

fn draw_process_header(
    ui: &mut Ui,
    snapshot: Option<&Snapshot>,
    hogs_only: &mut bool,
    actions: &mut UiActions,
) {
    let count = snapshot.map(|snapshot| snapshot.rows.len()).unwrap_or(0);
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(format!("PROCESSES ({count})"))
                .size(11.0)
                .strong()
                .color(MUTED),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui
                .checkbox(
                    hogs_only,
                    RichText::new("Hogs only").size(11.5).color(MUTED),
                )
                .changed()
            {
                actions.hogs_only = Some(*hogs_only);
            }
        });
    });
}

/// Draws the batch button and returns its normal height for layout fallback.
fn draw_hogs_button(ui: &mut Ui, snapshot: Option<&Snapshot>, actions: &mut UiActions) -> f32 {
    let hogs: Vec<ProcessRow> = snapshot
        .map(|snapshot| {
            snapshot
                .rows
                .iter()
                .filter(|row| is_hog(&row.name))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let count = hogs.len();
    let enabled = count > 0
        && snapshot
            .and_then(|snapshot| snapshot.error.as_ref())
            .is_none();
    let label = format!("Kill Background Hogs ({count})");
    let width = ui.available_width();

    let clicked = ui
        .scope(|ui| {
            style_danger(ui);
            let button = egui::Button::new(RichText::new(label).size(12.5))
                .min_size(Vec2::new(width, 24.0))
                .corner_radius(6);
            ui.add_enabled(enabled, button)
        })
        .inner;

    if clicked.clicked() {
        actions.kill_hogs = Some(hogs);
    }
    24.0
}

fn draw_process_list(
    ui: &mut Ui,
    snapshot: Option<&Snapshot>,
    hogs_only: bool,
    shift: bool,
    actions: &mut UiActions,
) {
    let Some(snapshot) = snapshot else {
        empty_state(ui, "Waiting for GPU data…");
        return;
    };

    if let Some(error) = &snapshot.error {
        ui.add_space(8.0);
        ui.label(
            RichText::new("GPU data unavailable")
                .size(13.5)
                .strong()
                .color(RED),
        );
        ui.add_space(2.0);
        ui.label(RichText::new(error).size(11.5).color(MUTED));
        ui.add_space(2.0);
        ui.label(
            RichText::new("Retrying every second…")
                .size(11.0)
                .color(MUTED),
        );
        return;
    }

    let visible: Vec<&ProcessRow> = snapshot
        .rows
        .iter()
        .filter(|row| !hogs_only || is_hog(&row.name))
        .collect();

    if visible.is_empty() {
        let message = if hogs_only && !snapshot.rows.is_empty() {
            "No background hogs are using GPU VRAM right now."
        } else {
            "No processes are using GPU VRAM right now."
        };
        empty_state(ui, message);
        return;
    }

    ui.spacing_mut().item_spacing.y = 2.0;
    for row in visible {
        if draw_process_row(ui, row) {
            actions.kill_row = Some((row.clone(), shift));
        }
    }
}

fn empty_state(ui: &mut Ui, message: &str) {
    ui.add_space(28.0);
    ui.vertical_centered(|ui| {
        ui.label(RichText::new(message).size(12.0).color(MUTED));
    });
}

fn draw_process_row(ui: &mut Ui, row: &ProcessRow) -> bool {
    let hog = is_hog(&row.name);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;

        let mut job = LayoutJob::default();
        if hog {
            job.append(
                "• ",
                0.0,
                TextFormat {
                    font_id: FontId::proportional(12.0),
                    color: AMBER,
                    ..Default::default()
                },
            );
        }
        job.append(
            &row.name,
            0.0,
            TextFormat {
                font_id: FontId::proportional(13.0),
                color: if hog { HOG_TEXT } else { TEXT },
                ..Default::default()
            },
        );
        job.append(
            &format!("  ·  {}", row.pid),
            0.0,
            TextFormat {
                font_id: FontId::proportional(11.5),
                color: MUTED,
                ..Default::default()
            },
        );
        job.wrap = TextWrapping {
            max_width: ROW_NAME_W,
            max_rows: 1,
            break_anywhere: true,
            overflow_character: Some('…'),
        };

        labeled_cell(
            ui,
            Vec2::new(ROW_NAME_W, 22.0),
            Label::new(job),
            Align::LEFT,
        )
        .on_hover_text(format!("{} (PID {})", row.name, row.pid));

        let vram_text = monitor::format_vram_short(row.vram_bytes);
        let vram_color = if row.vram_bytes.is_some() {
            TEXT
        } else {
            MUTED
        };
        labeled_cell(
            ui,
            Vec2::new(ROW_VRAM_W, 22.0),
            Label::new(
                RichText::new(vram_text)
                    .font(FontId::monospace(11.5))
                    .color(vram_color),
            ),
            Align::RIGHT,
        )
        .on_hover_text("Dedicated GPU memory used by this process");

        let response = danger_button(ui, "Kill", Vec2::new(ROW_KILL_W, 22.0), 12.0);
        let response = if is_critical_process(&row.name) {
            response.on_hover_text("Critical Windows process — always asks for confirmation")
        } else {
            response.on_hover_text("Shift+click to skip confirmation")
        };
        response.clicked()
    })
    .inner
}

/// Places a label in a fixed-size cell, aligned to the left or right instead of
/// being centered by the surrounding horizontal layout.
fn labeled_cell(ui: &mut Ui, size: Vec2, label: Label, align: Align) -> egui::Response {
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let layout = match align {
        Align::LEFT => Layout::left_to_right(Align::Center),
        Align::RIGHT => Layout::right_to_left(Align::Center),
        Align::Center => Layout::centered_and_justified(egui::Direction::LeftToRight),
    };
    let mut child = ui.new_child(UiBuilder::new().max_rect(rect).layout(layout));
    child.add(label)
}

fn style_danger(ui: &mut Ui) {
    let widgets = &mut ui.visuals_mut().widgets;
    widgets.inactive.weak_bg_fill = DANGER_BG;
    widgets.inactive.bg_stroke = Stroke::new(1.0, DANGER_BORDER);
    widgets.inactive.fg_stroke = Stroke::new(1.0, DANGER_TEXT);
    widgets.hovered.weak_bg_fill = DANGER_HOVER_BG;
    widgets.hovered.bg_stroke = Stroke::new(1.0, DANGER_HOVER_BORDER);
    widgets.hovered.fg_stroke = Stroke::new(1.0, Color32::from_rgb(255, 214, 214));
    widgets.active.weak_bg_fill = DANGER_ACTIVE_BG;
    widgets.active.bg_stroke = Stroke::new(1.0, DANGER_ACTIVE_BORDER);
    widgets.active.fg_stroke = Stroke::new(1.0, Color32::WHITE);
}

fn danger_button(ui: &mut Ui, text: &str, min_size: Vec2, font_size: f32) -> egui::Response {
    ui.scope(|ui| {
        style_danger(ui);
        ui.add(
            egui::Button::new(RichText::new(text).size(font_size))
                .min_size(min_size)
                .corner_radius(6),
        )
    })
    .inner
}

fn default_footer(snapshot: Option<&Snapshot>) -> FooterLine {
    let Some(snapshot) = snapshot else {
        return FooterLine {
            text: "Starting monitor…".to_string(),
            color: MUTED,
            detail: "Polling the GPU every second.".to_string(),
        };
    };

    if let Some(error) = &snapshot.error {
        return FooterLine {
            text: "GPU data unavailable · retrying every second".to_string(),
            color: MUTED,
            detail: error.clone(),
        };
    }

    if let Some(warning) = &snapshot.warning {
        return FooterLine {
            text: "Per-process data limited · hover for details".to_string(),
            color: AMBER,
            detail: warning.clone(),
        };
    }

    let (text, detail) = match snapshot.source {
        PerProcessSource::Nvml => (
            "Per-process VRAM from NVML · updates every 1 s",
            "NVML provides the per-process memory values directly.",
        ),
        PerProcessSource::WindowsCounters => (
            "Per-process VRAM via Windows GPU counters · updates every 1 s",
            "NVML does not expose per-process memory under WDDM, so values come from Windows' GPU Process Memory counters for the NVIDIA adapter.",
        ),
        PerProcessSource::Mixed => (
            "Per-process VRAM from NVML + Windows counters · updates every 1 s",
            "Some processes were reported by NVML and others by the Windows GPU Process Memory counters.",
        ),
        PerProcessSource::Unavailable => (
            "Per-process VRAM unavailable",
            "No process currently has a readable per-process VRAM value.",
        ),
    };

    FooterLine {
        text: text.to_string(),
        color: MUTED,
        detail: detail.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirmation_policy_protects_critical_processes() {
        // Ordinary processes: Shift+click bypasses the dialog.
        assert!(!confirmation_required("chrome.exe", true));
        assert!(confirmation_required("chrome.exe", false));

        // Critical Windows processes always require confirmation.
        assert!(confirmation_required("dwm.exe", true));
        assert!(confirmation_required("dwm.exe", false));
        assert!(confirmation_required(
            r"C:\Windows\System32\csrss.exe",
            true
        ));

        // Names that merely resemble a critical process are ordinary.
        assert!(!confirmation_required("dwm-helper.exe", true));
    }
}
