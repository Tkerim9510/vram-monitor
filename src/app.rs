//! egui user interface.

use eframe::egui::text::{LayoutJob, TextFormat, TextWrapping};
use eframe::egui::{
    self, Align, Color32, CornerRadius, FontId, Frame, Id, Label, Layout, Margin, RichText,
    ScrollArea, Sense, Stroke, TextStyle, Ui, UiBuilder, Vec2, ViewportCommand,
};

use crate::model::{
    AdapterSnapshot, AppSnapshot, AppState, MemoryModel, MetadataFreshness, PerProcessSource,
    ProcessData, ProcessMemoryAggregate, ProcessRow, Reading, Vendor, per_process_source,
    sum_process_memory,
};
use crate::monitor::{self, Monitor, UsageBar, is_hog};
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
    snapshot: Option<AppSnapshot>,
    always_on_top: bool,
    start_with_windows: bool,
    hogs_only: bool,
    windows_group_expanded: bool,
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
    toggle_windows_group: bool,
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
            windows_group_expanded: false,
            pending_kill: None,
            status,
        }
    }

    fn execute_kill(&mut self, targets: Vec<ProcessRow>, batch: bool, windows_directory: &str) {
        if targets.is_empty() {
            return;
        }

        if !batch {
            let row = &targets[0];
            let name = row.display_name();
            if row.is_protected() {
                self.status = Some(StatusMessage::error(
                    format!("Could not kill {name}: protected process"),
                    format!(
                        "Refused to terminate {name} (PID {}): protected Windows process.",
                        row.pid
                    ),
                ));
                return;
            }
            let Some(start_time) = row.start_time else {
                self.status = Some(StatusMessage::error(
                    format!("Could not kill {name}: process identity unavailable"),
                    format!(
                        "Failed to terminate {name} (PID {}): missing process creation time.",
                        row.pid
                    ),
                ));
                return;
            };
            match platform::terminate_verified(row.pid, start_time) {
                Ok(()) => {
                    self.monitor.request_refresh();
                    self.status = Some(StatusMessage::success(
                        format!("Killed {name} ({})", row.pid),
                        format!("Terminated {name} (PID {})", row.pid),
                    ));
                }
                Err(error) => {
                    self.status = Some(StatusMessage::error(
                        format!("Could not kill {name}: {error}"),
                        failure_detail(row, &error),
                    ));
                }
            }
            return;
        }

        let total = targets.len();
        let mut succeeded = 0usize;
        let mut failures: Vec<String> = Vec::new();
        let mut first_failure: Option<(String, String)> = None;

        for row in &targets {
            let name = row.display_name().to_string();
            let refusal = if row.is_protected() {
                Some("protected Windows process")
            } else if row.in_windows_group(windows_directory) {
                Some("Windows system process")
            } else {
                None
            };
            if let Some(reason) = refusal {
                failures.push(format!(
                    "Refused to terminate {name} (PID {}): {reason} excluded from batch actions.",
                    row.pid
                ));
                if first_failure.is_none() {
                    first_failure = Some((name, format!("{reason} excluded from batch actions")));
                }
                continue;
            }
            let Some(start_time) = row.start_time else {
                failures.push(format!(
                    "Failed to terminate {name} (PID {}): process identity unavailable.",
                    row.pid
                ));
                if first_failure.is_none() {
                    first_failure = Some((name, "process identity unavailable".to_string()));
                }
                continue;
            };
            match platform::terminate_verified(row.pid, start_time) {
                Ok(()) => succeeded += 1,
                Err(error) => {
                    failures.push(failure_detail(row, &error));
                    if first_failure.is_none() {
                        first_failure = Some((name, error.to_string()));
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
                    .map(|row| format!("{} (PID {})", row.display_name(), row.pid))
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

    fn show_confirm_modal(&mut self, ctx: &egui::Context, windows_directory: &str) {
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

                    let any_vram = request
                        .targets
                        .iter()
                        .any(|row| row.memory.is_available());
                    let total_vram: u64 = request
                        .targets
                        .iter()
                        .filter_map(|row| row.memory.value().copied())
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
                                            let vram = monitor::format_reading_short(row.memory);
                                            labeled_cell(
                                                ui,
                                                Vec2::new((row_width - 64.0).max(60.0), 16.0),
                                                Label::new(
                                                    RichText::new(format!(
                                                        "{}  ·  {}",
                                                        row.display_name(),
                                                        row.pid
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
                        RichText::new(format!("{}  (PID {})", row.display_name(), row.pid))
                            .size(13.5)
                            .color(TEXT),
                    );
                    ui.label(
                        RichText::new(format!(
                            "VRAM: {}",
                            monitor::format_reading_short(row.memory)
                        ))
                        .size(12.0)
                        .color(MUTED),
                    );
                    if row.is_protected() {
                        ui.label(
                            RichText::new(
                                "Protected Windows process. Termination is disabled.",
                            )
                            .size(11.5)
                            .color(RED),
                        );
                    } else if row.in_windows_group(windows_directory) {
                        ui.label(
                            RichText::new(
                                "Windows system process. Terminating it can disrupt Windows.",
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
            self.execute_kill(request.targets, request.batch, windows_directory);
        } else if !cancelled && !dismissed {
            self.pending_kill = Some(request);
        }
    }
}

/// Shift+click skips the confirmation dialog for ordinary processes only;
/// Windows system processes and protected names always require confirmation.
fn confirmation_required(row: &ProcessRow, shift_clicked: bool, windows_directory: &str) -> bool {
    !shift_clicked || row.requires_kill_confirmation(windows_directory)
}

/// Batch targets for Kill Background Hogs: only non-system, non-protected
/// processes whose executable name is one of the tracked hog names.
fn batch_hog_targets(rows: &[ProcessRow], windows_directory: &str) -> Vec<ProcessRow> {
    rows.iter()
        .filter(|row| row.can_mass_terminate(windows_directory) && is_hog(row.display_name()))
        .cloned()
        .collect()
}

fn format_process_group_sum(total: ProcessMemoryAggregate) -> String {
    match total {
        ProcessMemoryAggregate::Complete(bytes) => monitor::format_vram_short(Some(bytes)),
        ProcessMemoryAggregate::Partial { known, missing } => format!(
            "{}+ ({} N/A)",
            monitor::format_vram_short(Some(known)),
            missing
        ),
        ProcessMemoryAggregate::Unavailable { .. } => "N/A".to_string(),
    }
}

fn process_group_sum_detail(total: ProcessMemoryAggregate) -> String {
    match total {
        ProcessMemoryAggregate::Complete(bytes) => format!(
            "Windows processes total: {}",
            monitor::format_vram_short(Some(bytes))
        ),
        ProcessMemoryAggregate::Partial { known, missing } => format!(
            "Windows processes total: at least {} ({} N/A readings are not counted as zero)",
            monitor::format_vram_short(Some(known)),
            missing
        ),
        ProcessMemoryAggregate::Unavailable { missing } => format!(
            "Windows processes total: N/A ({} N/A readings are not counted as zero)",
            missing
        ),
    }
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
        row.display_name(),
        row.pid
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
        let windows_directory = platform::windows_directory();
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
        let footer = combine_footer(default_footer, status_footer);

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

            let no_adapters = matches!(
                snapshot.as_ref().map(|snapshot| &snapshot.state),
                Some(AppState::NoAdapters(_))
            );
            let list_height = if no_adapters {
                0.0
            } else {
                draw_process_header(ui, snapshot.as_ref(), &mut hogs_only, &mut actions);
                draw_hogs_button(ui, snapshot.as_ref(), windows_directory, &mut actions)
            };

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
                    draw_process_list(
                        ui,
                        snapshot.as_ref(),
                        hogs_only,
                        self.windows_group_expanded,
                        windows_directory,
                        shift,
                        &mut actions,
                    );
                });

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

        if actions.toggle_windows_group {
            self.windows_group_expanded = !self.windows_group_expanded;
        }

        if let Some((row, shift_clicked)) = actions.kill_row {
            if !confirmation_required(&row, shift_clicked, windows_directory) {
                self.execute_kill(vec![row], false, windows_directory);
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

        self.show_confirm_modal(&ctx, windows_directory);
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

const GIB_F64: f64 = 1024.0 * 1024.0 * 1024.0;

fn ready_adapter(snapshot: Option<&AppSnapshot>) -> Option<&AdapterSnapshot> {
    let snapshot = snapshot?;
    is_ready(snapshot)
        .then(|| snapshot.primary_adapter())
        .flatten()
}

fn is_ready(snapshot: &AppSnapshot) -> bool {
    matches!(snapshot.state, AppState::Ready)
}

fn header_name(snapshot: Option<&AppSnapshot>) -> String {
    match snapshot {
        None => "Detecting GPU…".to_string(),
        Some(snapshot) => match &snapshot.state {
            AppState::Detecting => "Detecting GPU…".to_string(),
            AppState::NoAdapters(_) => "No supported GPU found".to_string(),
            AppState::Ready => snapshot
                .primary_adapter()
                .map(|adapter| adapter.name().to_string())
                .unwrap_or_else(|| "No supported GPU found".to_string()),
        },
    }
}

fn format_usage_reading(used: Reading<u64>, capacity: Reading<u64>) -> String {
    match (used, capacity) {
        (Reading::Value(used), Reading::Value(total)) => monitor::format_usage(used, total),
        (Reading::Value(used), Reading::Unavailable(_)) => {
            format!("{:.1} / — GiB", used as f64 / GIB_F64)
        }
        (Reading::Unavailable(_), Reading::Value(total)) => {
            format!("— / {:.1} GiB", total as f64 / GIB_F64)
        }
        (Reading::Unavailable(_), Reading::Unavailable(_)) => "— / — GiB".to_string(),
    }
}

fn usage_ratio_reading(used: Reading<u64>, capacity: Reading<u64>) -> Option<f32> {
    let Reading::Value(used) = used else {
        return None;
    };
    let Reading::Value(total) = capacity else {
        return None;
    };
    monitor::usage_ratio(used, total)
}

fn usage_bar_reading(used: Reading<u64>, capacity: Reading<u64>) -> Option<UsageBar> {
    let Reading::Value(used) = used else {
        return None;
    };
    let Reading::Value(total) = capacity else {
        return None;
    };
    monitor::usage_bar(used, total)
}

fn percent_text(ratio: Option<f32>, over_capacity: bool) -> String {
    match ratio {
        Some(ratio) if over_capacity => {
            let total_rounded = ((ratio * 100.0).round() as i64).max(100);
            let excess_rounded = total_rounded - 100;
            if excess_rounded >= 1 {
                format!("{total_rounded}% (+{excess_rounded}% over)")
            } else {
                format!("{total_rounded}% of cap (over)")
            }
        }
        Some(ratio) => format!("{:.0}%", ratio * 100.0),
        None => "—".to_string(),
    }
}

fn format_bytes_gib(reading: Reading<u64>) -> String {
    match reading {
        Reading::Value(bytes) => format!("{:.2} GiB", bytes as f64 / GIB_F64),
        Reading::Unavailable(reason) => format!("unavailable ({})", reason.label()),
    }
}

fn header_usage_detail(adapter: &AdapterSnapshot) -> String {
    let mut detail = format!("Memory model: {}", adapter.memory_model().label());
    detail.push_str(&format!(
        "\nDedicated: {} ({})",
        format_usage_reading(adapter.dedicated_used, adapter.dedicated_capacity.total),
        adapter.dedicated_capacity.basis.label(),
    ));
    detail.push_str(&format!(
        "\nShared: {} ({})",
        format_usage_reading(adapter.shared_used, adapter.shared_capacity.total),
        adapter.shared_capacity.basis.label(),
    ));
    detail.push_str(&format!(
        "\nDedicated basis: {}",
        adapter.dedicated_capacity.basis.description()
    ));
    detail.push_str(&format!(
        "\nShared basis: {}",
        adapter.shared_capacity.basis.description()
    ));
    if let Some(metadata) = adapter.nvml_device_metadata {
        detail.push_str(&format!(
            "\nNVML device total (secondary metadata; not used for gauge capacity): {} [{}]",
            format_bytes_gib(metadata.total),
            metadata.freshness.label(),
        ));
        if metadata.freshness == MetadataFreshness::Stale {
            detail
                .push_str(" — latest rediscovery refresh failed; showing last successful reading");
        }
    }
    if let (Reading::Value(used), Reading::Value(total)) =
        (adapter.primary_used(), adapter.primary_capacity().total)
        && used > total
    {
        detail.push_str(&format!(
            "\nUsage exceeds reported capacity by {:.2} GiB; PDH usage and DXGI capacity come from different Windows sources and are not clamped.",
            (used - total) as f64 / GIB_F64
        ));
    }
    detail
}

fn draw_header(ui: &mut Ui, snapshot: Option<&AppSnapshot>) {
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0, CARD_BORDER))
        .corner_radius(10)
        .inner_margin(10)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 5.0);

            let adapter = ready_adapter(snapshot);
            let name = header_name(snapshot);
            let pool = adapter.map(AdapterSnapshot::display_pool);
            let model_label = adapter
                .map(|adapter| adapter.memory_model().label())
                .unwrap_or_default();
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let width = ui.available_width();
                if let Some(pool) = pool {
                    let pool_width = 64.0;
                    labeled_cell(
                        ui,
                        Vec2::new((width - pool_width - 4.0).max(100.0), 18.0),
                        Label::new(RichText::new(&name).size(14.0).strong().color(TEXT)).truncate(),
                        Align::LEFT,
                    )
                    .on_hover_text(&name);
                    let detail = adapter
                        .map(header_usage_detail)
                        .unwrap_or_else(|| format!("Memory model: {model_label}"));
                    labeled_cell(
                        ui,
                        Vec2::new(pool_width, 18.0),
                        Label::new(RichText::new(pool.short_label()).size(10.5).color(MUTED)),
                        Align::RIGHT,
                    )
                    .on_hover_text(format!(
                        "{} — {} memory model\n{}",
                        pool.label(),
                        model_label,
                        detail
                    ));
                } else {
                    labeled_cell(
                        ui,
                        Vec2::new(width, 18.0),
                        Label::new(RichText::new(&name).size(14.0).strong().color(TEXT)).truncate(),
                        Align::LEFT,
                    )
                    .on_hover_text(&name);
                }
            });

            let (usage_text, ratio, bar, over_capacity) = match adapter {
                Some(adapter) => {
                    let used = adapter.primary_used();
                    let capacity = adapter.primary_capacity();
                    let over_capacity = matches!(
                        (used, capacity.total),
                        (Reading::Value(used), Reading::Value(total)) if used > total
                    );
                    (
                        format_usage_reading(used, capacity.total),
                        usage_ratio_reading(used, capacity.total),
                        usage_bar_reading(used, capacity.total),
                        over_capacity,
                    )
                }
                None => ("— / — GiB".to_string(), None, None, false),
            };
            let usage_color_value = if over_capacity {
                RED
            } else if adapter.is_some_and(|adapter| adapter.primary_used().is_available()) {
                TEXT
            } else {
                MUTED
            };
            let percent_text = percent_text(ratio, over_capacity);
            let percent_color = if over_capacity {
                RED
            } else {
                ratio.map(usage_color).unwrap_or(MUTED)
            };

            ui.horizontal(|ui| {
                let response = ui.label(
                    RichText::new(usage_text)
                        .size(16.0)
                        .strong()
                        .color(usage_color_value),
                );
                if let Some(adapter) = adapter {
                    response.on_hover_text(header_usage_detail(adapter));
                }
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
            if let Some(bar) = bar {
                let fill_width = rect.width() * bar.fill_fraction;
                if fill_width > 0.0 {
                    let fill = egui::Rect::from_min_size(
                        rect.min,
                        Vec2::new(fill_width.clamp(4.0, rect.width()), rect.height()),
                    );
                    let bar_color = if bar.over_capacity {
                        RED
                    } else {
                        usage_color(ratio.unwrap_or(0.0))
                    };
                    painter.rect_filled(fill, 4, bar_color);
                }
                if bar.over_capacity {
                    // Full red bar with diagonal hatch marks: an explicit
                    // over-capacity indicator, not a clamped normal gauge.
                    let clipped = painter.with_clip_rect(rect);
                    let stripe =
                        Stroke::new(1.5, Color32::from_rgba_unmultiplied(255, 255, 255, 150));
                    let mut x = rect.left() - rect.height();
                    while x < rect.right() {
                        clipped.line_segment(
                            [
                                egui::pos2(x, rect.bottom()),
                                egui::pos2(x + rect.height(), rect.top()),
                            ],
                            stripe,
                        );
                        x += 8.0;
                    }
                }
            }
        });
}

fn process_header_text(snapshot: Option<&AppSnapshot>) -> String {
    let processes = snapshot
        .filter(|snapshot| is_ready(snapshot))
        .and_then(AppSnapshot::process_data);
    match processes {
        Some(ProcessData::Available(rows)) => format!("PROCESSES ({})", rows.len()),
        Some(ProcessData::Unavailable(_)) | None => "PROCESSES —".to_string(),
    }
}

fn draw_process_header(
    ui: &mut Ui,
    snapshot: Option<&AppSnapshot>,
    hogs_only: &mut bool,
    actions: &mut UiActions,
) {
    let available = ready_adapter(snapshot).is_some_and(|adapter| adapter.processes.is_available());
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(process_header_text(snapshot))
                .size(11.0)
                .strong()
                .color(MUTED),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let response = ui.add_enabled(
                available,
                egui::Checkbox::new(
                    hogs_only,
                    RichText::new("Hogs only").size(11.5).color(MUTED),
                ),
            );
            if response.changed() && available {
                actions.hogs_only = Some(*hogs_only);
            }
        });
    });
}

/// Draws the batch button and returns its normal height for layout fallback.
fn draw_hogs_button(
    ui: &mut Ui,
    snapshot: Option<&AppSnapshot>,
    windows_directory: &str,
    actions: &mut UiActions,
) -> f32 {
    let rows = ready_adapter(snapshot).and_then(|adapter| adapter.processes.rows());
    let available = rows.is_some();
    let hogs = rows
        .map(|rows| batch_hog_targets(rows, windows_directory))
        .unwrap_or_default();
    let count = hogs.len();
    let enabled = available && count > 0;
    let label = if available {
        format!("Kill Background Hogs ({count})")
    } else {
        "Kill Background Hogs".to_string()
    };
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

    if clicked.clicked() && enabled {
        actions.kill_hogs = Some(hogs);
    }
    24.0
}

fn process_memory_hover_text(adapter: &AdapterSnapshot) -> &'static str {
    if adapter.vendor() == Vendor::Nvidia {
        return "Dedicated GPU memory used by this process";
    }
    match adapter.memory_model() {
        MemoryModel::Discrete => "Dedicated GPU memory used by this process",
        MemoryModel::Unified => "Shared GPU memory used by this process",
        MemoryModel::Unknown => {
            "Dedicated GPU memory used by this process (memory model Unknown; Windows GPU Process Memory Dedicated Usage)"
        }
    }
}

fn process_counter_description(adapter: &AdapterSnapshot) -> &'static str {
    match adapter.memory_model() {
        MemoryModel::Discrete => "Dedicated Usage",
        MemoryModel::Unified => "Shared Usage",
        MemoryModel::Unknown => "Dedicated Usage (memory model Unknown)",
    }
}

fn process_unavailable_detail(reason: crate::model::UnavailableReason) -> &'static str {
    use crate::model::UnavailableReason;
    match reason {
        UnavailableReason::NotImplemented => {
            "Process-level monitoring is not available for this adapter yet."
        }
        UnavailableReason::CounterMissing => "Windows GPU process memory counters are unavailable.",
        UnavailableReason::AccessDenied => "Access to GPU process counters was denied.",
        UnavailableReason::Unsupported => {
            "Process-level memory tracking is not supported on this system."
        }
        UnavailableReason::InitFailed(_) => "The process memory backend could not be initialized.",
        UnavailableReason::DeviceRemoved => "The adapter was removed.",
        UnavailableReason::NotApplicable => {
            "Process-level memory tracking is not applicable for this adapter."
        }
        UnavailableReason::NoData => "Windows reported no process GPU memory data.",
    }
}

fn draw_process_unavailable(ui: &mut Ui, reason: crate::model::UnavailableReason) {
    ui.add_space(8.0);
    ui.label(
        RichText::new("Process-level VRAM tracking unavailable")
            .size(13.0)
            .strong()
            .color(MUTED),
    );
    ui.add_space(2.0);
    ui.label(
        RichText::new(process_unavailable_detail(reason))
            .size(11.5)
            .color(MUTED),
    );
}

fn draw_process_list(
    ui: &mut Ui,
    snapshot: Option<&AppSnapshot>,
    hogs_only: bool,
    windows_group_expanded: bool,
    windows_directory: &str,
    shift: bool,
    actions: &mut UiActions,
) {
    let Some(snapshot) = snapshot else {
        empty_state(ui, "Waiting for GPU data…");
        return;
    };

    if let AppState::NoAdapters(diagnostic) = &snapshot.state {
        ui.add_space(20.0);
        ui.vertical_centered(|ui| {
            ui.label(
                RichText::new("No supported GPU found")
                    .size(13.5)
                    .strong()
                    .color(TEXT),
            );
            ui.add_space(4.0);
            ui.label(
                RichText::new(diagnostic.to_string())
                    .size(11.0)
                    .color(MUTED),
            );
            ui.add_space(4.0);
            ui.label(
                RichText::new("Retrying automatically…")
                    .size(11.0)
                    .color(MUTED),
            );
        });
        return;
    }

    if matches!(snapshot.state, AppState::Detecting) {
        empty_state(ui, "Detecting GPU…");
        return;
    }

    let Some(adapter) = snapshot.primary_adapter() else {
        empty_state(ui, "No supported GPU found");
        return;
    };

    let rows = match &adapter.processes {
        ProcessData::Available(rows) => rows.as_slice(),
        ProcessData::Unavailable(reason) => {
            draw_process_unavailable(ui, *reason);
            return;
        }
    };

    let visible: Vec<&ProcessRow> = rows
        .iter()
        .filter(|row| !hogs_only || is_hog(row.display_name()))
        .collect();

    if visible.is_empty() {
        let message = if hogs_only && !rows.is_empty() {
            "No background hogs are using GPU VRAM right now."
        } else {
            "No processes are using GPU VRAM right now."
        };
        empty_state(ui, message);
        return;
    }

    ui.spacing_mut().item_spacing.y = 2.0;
    let memory_hover = process_memory_hover_text(adapter);
    // Filtering happens before grouping so the Windows aggregate hides when
    // no member row remains visible under "Hogs only".
    let windows_rows: Vec<&ProcessRow> = visible
        .iter()
        .copied()
        .filter(|row| row.in_windows_group(windows_directory))
        .collect();
    let other_rows: Vec<&ProcessRow> = visible
        .iter()
        .copied()
        .filter(|row| !row.in_windows_group(windows_directory))
        .collect();

    if !windows_rows.is_empty() {
        if draw_windows_group_row(ui, &windows_rows, windows_group_expanded) {
            actions.toggle_windows_group = true;
        }
        if windows_group_expanded {
            for row in &windows_rows {
                if draw_process_row(ui, row, memory_hover, windows_directory, true) {
                    actions.kill_row = Some(((*row).clone(), shift));
                }
            }
        }
    }

    for row in other_rows {
        if draw_process_row(ui, row, memory_hover, windows_directory, false) {
            actions.kill_row = Some((row.clone(), shift));
        }
    }
}

fn draw_windows_group_row(ui: &mut Ui, rows: &[&ProcessRow], expanded: bool) -> bool {
    let total = sum_process_memory(rows.iter().copied());
    let sum_text = format_process_group_sum(total);
    let sum_color = match total {
        ProcessMemoryAggregate::Complete(_) => TEXT,
        ProcessMemoryAggregate::Partial { .. } => AMBER,
        ProcessMemoryAggregate::Unavailable { .. } => MUTED,
    };
    let sum_width = ROW_VRAM_W + ROW_KILL_W + 6.0;

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        // The triangle glyphs are only present in the monospace fallback font,
        // not in Ubuntu-Light used for the proportional label.
        let mut job = LayoutJob::default();
        job.append(
            if expanded { "▾ " } else { "▸ " },
            0.0,
            TextFormat {
                font_id: FontId::monospace(11.0),
                color: TEXT,
                ..Default::default()
            },
        );
        job.append(
            &format!("Windows ({})", rows.len()),
            0.0,
            TextFormat {
                font_id: FontId::proportional(13.0),
                color: TEXT,
                ..Default::default()
            },
        );
        let label = Label::new(job).sense(Sense::click()).truncate();
        let label_response = labeled_cell(ui, Vec2::new(ROW_NAME_W, 22.0), label, Align::LEFT)
            .on_hover_text(
                "Processes whose executable path is inside the Windows directory, \
             plus protected Windows processes whose path is unavailable. \
             Click to expand or collapse; no group kill action is available.",
            );
        let toggled = label_response.clicked();

        labeled_cell(
            ui,
            Vec2::new(sum_width, 22.0),
            Label::new(
                RichText::new(sum_text)
                    .font(FontId::monospace(11.5))
                    .color(sum_color),
            )
            .truncate(),
            Align::RIGHT,
        )
        .on_hover_text(process_group_sum_detail(total));
        toggled
    })
    .inner
}

fn empty_state(ui: &mut Ui, message: &str) {
    ui.add_space(28.0);
    ui.vertical_centered(|ui| {
        ui.label(RichText::new(message).size(12.0).color(MUTED));
    });
}

fn draw_process_row(
    ui: &mut Ui,
    row: &ProcessRow,
    memory_hover: &str,
    windows_directory: &str,
    indent: bool,
) -> bool {
    let name = row.display_name();
    let hog = is_hog(name);
    let protected = row.is_protected();
    let indent_width = if indent { 14.0 } else { 0.0 };
    let name_width = ROW_NAME_W - indent_width;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        if indent_width > 0.0 {
            // Account for the horizontal item spacing that follows the spacer.
            ui.add_space((indent_width - 6.0).max(0.0));
        }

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
            name,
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
            max_width: name_width,
            max_rows: 1,
            break_anywhere: true,
            overflow_character: Some('…'),
        };

        let hover_text = match row.path.as_deref() {
            Some(path) => format!("{name} (PID {})\n{path}", row.pid),
            None => format!("{name} (PID {})", row.pid),
        };
        labeled_cell(
            ui,
            Vec2::new(name_width, 22.0),
            Label::new(job),
            Align::LEFT,
        )
        .on_hover_text(hover_text);

        let vram_text = monitor::format_reading_short(row.memory);
        let vram_color = if row.memory.is_available() {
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
        .on_hover_text(memory_hover);

        if protected {
            labeled_cell(
                ui,
                Vec2::new(ROW_KILL_W, 22.0),
                Label::new(RichText::new("Protected").size(9.0).color(MUTED)).truncate(),
                Align::Center,
            )
            .on_hover_text("Protected Windows process — termination disabled");
            false
        } else {
            let enabled = row.can_terminate();
            let response =
                danger_button_enabled(ui, "Kill", Vec2::new(ROW_KILL_W, 22.0), 12.0, enabled);
            let response = if !enabled {
                response.on_hover_text("Process identity unavailable — termination disabled")
            } else if row.requires_kill_confirmation(windows_directory) {
                response.on_hover_text("Windows system process — always asks for confirmation")
            } else {
                response.on_hover_text("Shift+click to skip confirmation")
            };
            response.clicked() && enabled
        }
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
    danger_button_enabled(ui, text, min_size, font_size, true)
}

fn danger_button_enabled(
    ui: &mut Ui,
    text: &str,
    min_size: Vec2,
    font_size: f32,
    enabled: bool,
) -> egui::Response {
    ui.scope(|ui| {
        style_danger(ui);
        ui.add_enabled(
            enabled,
            egui::Button::new(RichText::new(text).size(font_size))
                .min_size(min_size)
                .corner_radius(6),
        )
    })
    .inner
}

fn diagnostics_text(adapter: &AdapterSnapshot) -> String {
    adapter
        .diagnostics
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

/// Status messages must not unconditionally hide warning/diagnostic footer
/// states. When the default footer is a warning, keep both messages concise in
/// the single-line footer and combine their hover details.
fn combine_footer(default: FooterLine, status: Option<FooterLine>) -> FooterLine {
    let Some(status) = status else {
        return default;
    };
    if default.color != AMBER {
        return status;
    }
    let color = if status.color == RED { RED } else { AMBER };
    let detail = match (status.detail.is_empty(), default.detail.is_empty()) {
        (false, false) => format!("{}; {}", status.detail, default.detail),
        (false, true) => status.detail,
        (true, false) => default.detail,
        (true, true) => String::new(),
    };
    FooterLine {
        text: format!("{} · {}", status.text, default.text),
        color,
        detail,
    }
}

fn default_footer(snapshot: Option<&AppSnapshot>) -> FooterLine {
    let Some(snapshot) = snapshot else {
        return FooterLine {
            text: "Starting monitor…".to_string(),
            color: MUTED,
            detail: "Polling the GPU every second.".to_string(),
        };
    };

    match &snapshot.state {
        AppState::Detecting => FooterLine {
            text: "Detecting GPU…".to_string(),
            color: MUTED,
            detail: "Enumerating display adapters.".to_string(),
        },
        AppState::NoAdapters(diagnostic) => FooterLine {
            text: "No supported GPU found".to_string(),
            color: MUTED,
            detail: diagnostic.to_string(),
        },
        AppState::Ready => {
            let Some(adapter) = snapshot.primary_adapter() else {
                return FooterLine {
                    text: "No supported GPU found".to_string(),
                    color: MUTED,
                    detail: "No display adapter is available.".to_string(),
                };
            };

            if let Some(reason) = adapter.primary_used().reason() {
                let mut detail = format!(
                    "{} unavailable: {}.",
                    adapter.display_pool().label(),
                    reason.label()
                );
                if !adapter.diagnostics.is_empty() {
                    detail.push_str(" Diagnostics: ");
                    detail.push_str(&diagnostics_text(adapter));
                }
                return FooterLine {
                    text: "GPU memory usage unavailable · showing capacity only".to_string(),
                    color: AMBER,
                    detail,
                };
            }

            if let Some((used, total)) =
                match (adapter.primary_used(), adapter.primary_capacity().total) {
                    (Reading::Value(used), Reading::Value(total)) if used > total => {
                        Some((used, total))
                    }
                    _ => None,
                }
            {
                let mut detail = format!(
                    "{} usage is {:.2} GiB above the displayed {} ({}). Usage and capacity come from different Windows/backend sources and are shown without clamping.",
                    adapter.display_pool().label(),
                    (used - total) as f64 / GIB_F64,
                    adapter.primary_capacity().basis.label(),
                    adapter.primary_capacity().basis.description(),
                );
                let has_diagnostics = !adapter.diagnostics.is_empty();
                if has_diagnostics {
                    detail.push_str(" Diagnostics: ");
                    detail.push_str(&diagnostics_text(adapter));
                }
                return FooterLine {
                    text: if has_diagnostics {
                        "GPU usage exceeds reported capacity · GPU data limited".to_string()
                    } else {
                        "GPU usage exceeds reported capacity".to_string()
                    },
                    color: AMBER,
                    detail,
                };
            }

            if !adapter.diagnostics.is_empty() {
                return FooterLine {
                    text: "GPU data limited · hover for details".to_string(),
                    color: AMBER,
                    detail: diagnostics_text(adapter),
                };
            }

            if let Some(reason) = adapter.processes.reason() {
                return FooterLine {
                    text: "Per-process VRAM unavailable".to_string(),
                    color: MUTED,
                    detail: process_unavailable_detail(reason).to_string(),
                };
            }

            let (text, detail) = match per_process_source(&adapter.processes) {
                PerProcessSource::Nvml => (
                    "Per-process VRAM from NVML · updates every 1 s",
                    format!(
                        "NVML provides the per-process memory values directly. Capacity shown: {} ({}).",
                        adapter.primary_capacity().basis.label(),
                        adapter.primary_capacity().basis.description(),
                    ),
                ),
                PerProcessSource::WindowsCounters => (
                    "Per-process VRAM via Windows GPU counters · updates every 1 s",
                    if adapter.vendor() == Vendor::Nvidia {
                        format!(
                            "Values come from the Windows GPU Process Memory counters for this adapter. Capacity shown: {} ({}).",
                            adapter.primary_capacity().basis.label(),
                            adapter.primary_capacity().basis.description(),
                        )
                    } else {
                        format!(
                            "Values come from the Windows GPU Process Memory {} counter for this adapter. Capacity shown: {} ({}).",
                            process_counter_description(adapter),
                            adapter.primary_capacity().basis.label(),
                            adapter.primary_capacity().basis.description(),
                        )
                    },
                ),
                PerProcessSource::Mixed => (
                    "Per-process VRAM from NVML + Windows counters · updates every 1 s",
                    format!(
                        "Some processes were reported by NVML and others by the Windows GPU Process Memory counters. Capacity shown: {} ({}).",
                        adapter.primary_capacity().basis.label(),
                        adapter.primary_capacity().basis.description(),
                    ),
                ),
                PerProcessSource::Unavailable => (
                    "Per-process VRAM unavailable",
                    format!(
                        "No process currently has a readable per-process VRAM value. Capacity shown: {} ({}).",
                        adapter.primary_capacity().basis.label(),
                        adapter.primary_capacity().basis.description(),
                    ),
                ),
            };

            FooterLine {
                text: text.to_string(),
                color: MUTED,
                detail,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::{Backend, Diagnostic, DiagnosticCategory};
    use crate::model::{
        AdapterDescriptor, AdapterIds, AdapterLuid, AdapterTotals, AdapterTraits, Capability,
        Capacity, MemoryModel, MemoryPool, NvmlDeviceMetadata, StableAdapterKey, UnavailableReason,
    };

    fn adapter_snapshot(
        name: &str,
        vendor_id: u32,
        model: MemoryModel,
        total: u64,
        used: Reading<u64>,
        processes: ProcessData,
    ) -> AdapterSnapshot {
        const MIB_U64: u64 = 1024 * 1024;
        let luid = AdapterLuid::new(0, 0x14C41);
        let traits = match model {
            MemoryModel::Discrete => AdapterTraits {
                is_hardware: Some(true),
                is_integrated: Some(false),
                has_display_output: Some(true),
                ..Default::default()
            },
            MemoryModel::Unified => AdapterTraits {
                is_hardware: Some(true),
                is_integrated: Some(true),
                has_display_output: Some(true),
                ..Default::default()
            },
            MemoryModel::Unknown => AdapterTraits::default(),
        };
        let (dedicated_total, shared_total, dedicated_used, shared_used) = match model {
            MemoryModel::Discrete => (
                Reading::Value(total),
                Reading::Value(0),
                used,
                Reading::Unavailable(UnavailableReason::NotApplicable),
            ),
            MemoryModel::Unified => (
                Reading::Value(128 * MIB_U64),
                Reading::Value(total),
                Reading::Unavailable(UnavailableReason::NotApplicable),
                used,
            ),
            MemoryModel::Unknown => (
                Reading::Value(total),
                Reading::Value(total.saturating_mul(2)),
                used,
                Reading::Unavailable(UnavailableReason::NotApplicable),
            ),
        };
        let descriptor = AdapterDescriptor::new(
            luid,
            StableAdapterKey {
                vendor_id,
                device_id: 0x7480,
                subsys_id: 0x40FA_1458,
                name: name.to_string(),
                occurrence_index: 0,
            },
            name,
            AdapterIds {
                vendor_id,
                device_id: 0x7480,
                subsys_id: 0x40FA_1458,
                revision: 0xA1,
            },
            traits,
            true,
            AdapterTotals::new(dedicated_total, shared_total),
        );
        let dedicated_capacity = Capacity::dxgi_dedicated(dedicated_total);
        let shared_capacity = Capacity::dxgi_shared(shared_total);
        AdapterSnapshot {
            descriptor,
            dedicated_capacity,
            shared_capacity,
            nvml_device_metadata: None,
            dedicated_used,
            shared_used,
            processes,
            capabilities: Vec::<Capability>::new(),
            diagnostics: Vec::new(),
        }
    }

    #[test]
    fn header_name_never_uses_vendor_fallback() {
        assert_eq!(header_name(None), "Detecting GPU…");
        let diagnostic = Diagnostic::new(
            DiagnosticCategory::Discovery,
            "EnumAdapters1",
            Backend::Dxgi,
            "No adapters",
        );
        let no_adapters = AppSnapshot::no_adapters(diagnostic);
        assert_eq!(header_name(Some(&no_adapters)), "No supported GPU found");

        let intel = adapter_snapshot(
            "Intel(R) UHD Graphics 770",
            0x8086,
            MemoryModel::Unified,
            16 * 1024 * 1024 * 1024,
            Reading::Value(2 * 1024 * 1024 * 1024),
            ProcessData::Unavailable(UnavailableReason::NotImplemented),
        );
        let snapshot = AppSnapshot::ready(vec![intel]);
        let name = header_name(Some(&snapshot));
        assert_eq!(name, "Intel(R) UHD Graphics 770");
        assert!(!name.contains("NVIDIA"));
    }

    #[test]
    fn unavailable_usage_renders_dashes_not_zero() {
        let total = Reading::Value(12 * 1024 * 1024 * 1024);
        let unavailable = Reading::Unavailable(UnavailableReason::NoData);
        assert_eq!(format_usage_reading(unavailable, total), "— / 12.0 GiB");
        assert_eq!(usage_ratio_reading(unavailable, total), None);
        assert_eq!(
            format_usage_reading(Reading::Value(0), total),
            "0.0 / 12.0 GiB"
        );
        assert_eq!(usage_ratio_reading(Reading::Value(0), total), Some(0.0));

        let snapshot = AppSnapshot::ready(vec![adapter_snapshot(
            "AMD Radeon RX 7700 XT",
            0x1002,
            MemoryModel::Discrete,
            12 * 1024 * 1024 * 1024,
            unavailable,
            ProcessData::Unavailable(UnavailableReason::NotImplemented),
        )]);
        let footer = default_footer(Some(&snapshot));
        assert_eq!(
            footer.text,
            "GPU memory usage unavailable · showing capacity only"
        );
        assert!(footer.detail.contains("Dedicated GPU memory unavailable"));
        assert!(!footer.detail.contains("0.0"));
    }

    #[test]
    fn usage_formatting_handles_below_equal_over_and_missing_readings() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let unavailable = Reading::Unavailable(UnavailableReason::NoData);
        let capacity = Reading::Value(8 * GIB);

        assert_eq!(
            format_usage_reading(Reading::Value(3 * GIB), capacity),
            "3.0 / 8.0 GiB"
        );
        assert_eq!(
            format_usage_reading(Reading::Value(8 * GIB), capacity),
            "8.0 / 8.0 GiB"
        );
        assert_eq!(
            format_usage_reading(Reading::Value(8 * GIB + GIB / 5), capacity),
            "8.2 / 8.0 GiB (over)"
        );
        assert_eq!(
            format_usage_reading(Reading::Value(3 * GIB), unavailable),
            "3.0 / — GiB"
        );
        assert_eq!(format_usage_reading(unavailable, capacity), "— / 8.0 GiB");
        assert_eq!(format_usage_reading(unavailable, unavailable), "— / — GiB");

        let ratio = usage_ratio_reading(Reading::Value(8 * GIB + GIB / 5), capacity);
        assert!(ratio.is_some_and(|r| r > 1.0));
        assert_eq!(percent_text(ratio, true), "103% (+3% over)");
        assert_eq!(percent_text(Some(0.5), false), "50%");
        assert_eq!(percent_text(None, false), "—");

        let bar = usage_bar_reading(Reading::Value(8 * GIB + GIB / 5), capacity).unwrap();
        assert!(bar.over_capacity);
        assert_eq!(bar.fill_fraction, 1.0);
        assert_eq!(
            usage_bar_reading(Reading::Value(3 * GIB), unavailable),
            None
        );
        assert_eq!(usage_bar_reading(unavailable, capacity), None);
        assert_eq!(
            usage_ratio_reading(Reading::Value(3 * GIB), unavailable),
            None
        );

        let snapshot = AppSnapshot::ready(vec![adapter_snapshot(
            "AMD Radeon RX 7700 XT",
            0x1002,
            MemoryModel::Discrete,
            8 * GIB,
            Reading::Value(8 * GIB + GIB / 5),
            ProcessData::Unavailable(UnavailableReason::NotImplemented),
        )]);
        let footer = default_footer(Some(&snapshot));
        assert_eq!(footer.text, "GPU usage exceeds reported capacity");
        assert!(footer.detail.contains("without clamping"));
        assert!(footer.detail.contains("DXGI dedicated segment"));
    }

    #[test]
    fn unavailable_processes_never_show_zero_count_or_empty_state() {
        let snapshot = AppSnapshot::ready(vec![adapter_snapshot(
            "AMD Radeon RX 7700 XT",
            0x1002,
            MemoryModel::Discrete,
            12 * 1024 * 1024 * 1024,
            Reading::Value(1024),
            ProcessData::Unavailable(UnavailableReason::NotImplemented),
        )]);
        let label = process_header_text(Some(&snapshot));
        assert_eq!(label, "PROCESSES —");
        assert!(!label.contains("(0)"));
        assert!(!process_unavailable_detail(UnavailableReason::NotImplemented).is_empty());
        let footer = default_footer(Some(&snapshot));
        assert_eq!(footer.text, "Per-process VRAM unavailable");

        let empty_available = AppSnapshot::ready(vec![adapter_snapshot(
            "AMD Radeon RX 7700 XT",
            0x1002,
            MemoryModel::Discrete,
            12 * 1024 * 1024 * 1024,
            Reading::Value(1024),
            ProcessData::Available(Vec::new()),
        )]);
        assert_eq!(process_header_text(Some(&empty_available)), "PROCESSES (0)");
    }

    #[test]
    fn unified_adapter_uses_shared_pool_label_and_keeps_dedicated_info_visible() {
        let snapshot = AppSnapshot::ready(vec![adapter_snapshot(
            "Intel(R) UHD Graphics 770",
            0x8086,
            MemoryModel::Unified,
            16 * 1024 * 1024 * 1024,
            Reading::Value(2 * 1024 * 1024 * 1024),
            ProcessData::Unavailable(UnavailableReason::NotImplemented),
        )]);
        let adapter = ready_adapter(Some(&snapshot)).unwrap();
        assert_eq!(adapter.memory_model(), MemoryModel::Unified);
        assert_eq!(adapter.primary_pool(), Some(MemoryPool::Shared));
        assert_eq!(adapter.display_pool(), MemoryPool::Shared);
        assert_eq!(
            format_usage_reading(adapter.primary_used(), adapter.primary_total()),
            "2.0 / 16.0 GiB"
        );
        let detail = header_usage_detail(adapter);
        assert!(detail.contains("Memory model: Unified"));
        assert!(detail.contains("Dedicated: — / 0.1 GiB"));
        assert!(detail.contains("Shared: 2.0 / 16.0 GiB"));
        assert!(detail.contains("DXGI dedicated segment"));
    }

    #[test]
    fn unknown_model_shows_dedicated_info_and_nvml_metadata_semantics() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let mut snapshot = AppSnapshot::ready(vec![adapter_snapshot(
            "Unknown Hardware GPU",
            0x1234,
            MemoryModel::Unknown,
            8 * GIB,
            Reading::Value(3 * GIB),
            ProcessData::Unavailable(UnavailableReason::NotImplemented),
        )]);
        let adapter = &snapshot.adapters[0];
        assert_eq!(adapter.memory_model(), MemoryModel::Unknown);
        assert_eq!(adapter.primary_pool(), None);
        assert_eq!(adapter.display_pool(), MemoryPool::Dedicated);
        assert_eq!(
            format_usage_reading(adapter.primary_used(), adapter.primary_total()),
            "3.0 / 8.0 GiB"
        );
        let detail = header_usage_detail(adapter);
        assert!(detail.contains("Dedicated: 3.0 / 8.0 GiB"));
        assert!(detail.contains("Shared:"));
        assert!(detail.contains("Memory model: Unknown"));

        // NVML device total is shown as secondary metadata and never replaces
        // the DXGI capacity used by the gauge, percentages, or overflow math.
        let dxgi_segment = snapshot.adapters[0].descriptor.dedicated_total;
        let nvml_total = 8 * GIB - 4 * 1024 * 1024;
        snapshot.adapters[0].nvml_device_metadata = Some(NvmlDeviceMetadata::current(nvml_total));
        let adapter = &snapshot.adapters[0];
        assert_eq!(adapter.primary_total(), dxgi_segment);
        assert_eq!(
            format_usage_reading(adapter.primary_used(), adapter.primary_total()),
            "3.0 / 8.0 GiB"
        );
        let detail = header_usage_detail(adapter);
        assert!(detail.contains("NVML device total"));
        assert!(detail.contains("secondary metadata"));
        assert!(detail.contains("not used for gauge capacity"));
        assert!(detail.contains("DXGI dedicated segment"));
        assert!(detail.contains("[current]"));

        snapshot.adapters[0].nvml_device_metadata = Some(NvmlDeviceMetadata::stale(nvml_total));
        let detail = header_usage_detail(&snapshot.adapters[0]);
        assert!(detail.contains("[stale]"));
        assert!(detail.contains("latest rediscovery refresh failed"));

        snapshot.adapters[0].nvml_device_metadata = Some(NvmlDeviceMetadata::unavailable());
        let detail = header_usage_detail(&snapshot.adapters[0]);
        assert!(detail.contains("[unavailable]"));
        assert!(detail.contains("unavailable (no data reported)"));
    }

    #[test]
    fn nvml_metadata_does_not_change_gauge_ratio_or_overflow_math() {
        const GIB: u64 = 1024 * 1024 * 1024;
        const MIB: u64 = 1024 * 1024;
        let dxgi_total = 8 * GIB - 239 * MIB;
        let nvml_total = 8 * GIB - 4 * MIB;
        let used = dxgi_total + 100 * MIB;
        let mut snapshot = AppSnapshot::ready(vec![adapter_snapshot(
            "NVIDIA GeForce RTX 4060 Ti",
            0x10DE,
            MemoryModel::Discrete,
            dxgi_total,
            Reading::Value(used),
            ProcessData::Unavailable(UnavailableReason::NotImplemented),
        )]);
        snapshot.adapters[0].nvml_device_metadata = Some(NvmlDeviceMetadata::current(nvml_total));
        let adapter = &snapshot.adapters[0];
        assert_eq!(adapter.primary_total(), Reading::Value(dxgi_total));
        assert!(used > dxgi_total && used < nvml_total);
        assert_eq!(
            format_usage_reading(adapter.primary_used(), adapter.primary_total()),
            format!(
                "{:.1} / {:.1} GiB (over)",
                used as f64 / GIB_F64,
                dxgi_total as f64 / GIB_F64
            )
        );
        let ratio = usage_ratio_reading(adapter.primary_used(), adapter.primary_total()).unwrap();
        assert!(ratio > 1.0);
        let bar = usage_bar_reading(adapter.primary_used(), adapter.primary_total()).unwrap();
        assert!(bar.over_capacity);
        let footer = default_footer(Some(&snapshot));
        assert_eq!(footer.text, "GPU usage exceeds reported capacity");
        assert!(footer.detail.contains("DXGI dedicated segment"));

        // Missing DXGI capacity leaves the gauge unavailable even when NVML
        // metadata has a value.
        let mut missing_dxgi = AppSnapshot::ready(vec![adapter_snapshot(
            "NVIDIA GeForce RTX 4060 Ti",
            0x10DE,
            MemoryModel::Discrete,
            dxgi_total,
            Reading::Value(used),
            ProcessData::Unavailable(UnavailableReason::NotImplemented),
        )]);
        missing_dxgi.adapters[0].dedicated_capacity =
            Capacity::dxgi_dedicated(Reading::Unavailable(UnavailableReason::NoData));
        missing_dxgi.adapters[0].descriptor.dedicated_total =
            Reading::Unavailable(UnavailableReason::NoData);
        missing_dxgi.adapters[0].nvml_device_metadata =
            Some(NvmlDeviceMetadata::current(nvml_total));
        let adapter = &missing_dxgi.adapters[0];
        assert_eq!(
            adapter.primary_total(),
            Reading::Unavailable(UnavailableReason::NoData)
        );
        assert_eq!(
            format_usage_reading(adapter.primary_used(), adapter.primary_total()),
            format!("{:.1} / — GiB", used as f64 / GIB_F64)
        );
        assert_eq!(
            usage_ratio_reading(adapter.primary_used(), adapter.primary_total()),
            None
        );
        assert_eq!(
            usage_bar_reading(adapter.primary_used(), adapter.primary_total()),
            None
        );
    }

    #[test]
    fn over_capacity_percentage_wording_is_unambiguous_for_normal_and_tiny_overages() {
        assert_eq!(percent_text(Some(1.25), true), "125% (+25% over)");
        assert_eq!(percent_text(Some(1.001), true), "100% of cap (over)");
        assert_eq!(percent_text(Some(1.000_1), true), "100% of cap (over)");
        assert_eq!(percent_text(Some(1.0), false), "100%");
    }

    #[test]
    fn footer_shows_over_capacity_warning_and_backend_diagnostics_together() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let mut snapshot = AppSnapshot::ready(vec![adapter_snapshot(
            "NVIDIA GeForce RTX 4060 Ti",
            0x10DE,
            MemoryModel::Discrete,
            8 * GIB,
            Reading::Value(8 * GIB + GIB / 5),
            ProcessData::Unavailable(UnavailableReason::NotImplemented),
        )]);
        let diagnostic = Diagnostic::new(
            DiagnosticCategory::Driver,
            "nvmlDeviceGetMemoryInfo",
            Backend::Nvml,
            "NVML device total refresh failed",
        );
        snapshot.adapters[0].diagnostics.push(diagnostic);
        let footer = default_footer(Some(&snapshot));
        assert!(footer.text.contains("GPU usage exceeds reported capacity"));
        assert!(footer.text.contains("GPU data limited"));
        assert!(footer.detail.contains("without clamping"));
        assert!(footer.detail.contains("DXGI dedicated segment"));
        assert!(footer.detail.contains("Diagnostics:"));
        assert!(footer.detail.contains("NVML device total refresh failed"));
    }

    #[test]
    fn status_message_does_not_hide_over_capacity_warning_in_footer() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let mut snapshot = AppSnapshot::ready(vec![adapter_snapshot(
            "NVIDIA GeForce RTX 4060 Ti",
            0x10DE,
            MemoryModel::Discrete,
            8 * GIB,
            Reading::Value(8 * GIB + GIB / 5),
            ProcessData::Unavailable(UnavailableReason::NotImplemented),
        )]);
        snapshot.adapters[0].diagnostics.push(Diagnostic::new(
            DiagnosticCategory::Driver,
            "nvmlDeviceGetMemoryInfo",
            Backend::Nvml,
            "NVML device total refresh failed",
        ));
        let status = FooterLine {
            text: "Killed chrome.exe (42)".to_string(),
            color: GREEN,
            detail: "Terminated chrome.exe (PID 42)".to_string(),
        };

        let footer = combine_footer(default_footer(Some(&snapshot)), Some(status));
        assert!(footer.text.contains("Killed chrome.exe (42)"));
        assert!(footer.text.contains("GPU usage exceeds reported capacity"));
        assert!(footer.text.contains("GPU data limited"));
        assert!(footer.detail.contains("Terminated chrome.exe (PID 42)"));
        assert!(footer.detail.contains("NVML device total refresh failed"));
    }

    #[test]
    fn process_memory_labels_follow_memory_model_and_keep_nvidia_dedicated() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let nvidia = AppSnapshot::ready(vec![adapter_snapshot(
            "NVIDIA GeForce RTX 4060 Ti",
            0x10DE,
            MemoryModel::Discrete,
            8 * GIB,
            Reading::Value(GIB),
            ProcessData::Unavailable(UnavailableReason::NotImplemented),
        )]);
        assert_eq!(
            process_memory_hover_text(&nvidia.adapters[0]),
            "Dedicated GPU memory used by this process"
        );

        let amd = AppSnapshot::ready(vec![adapter_snapshot(
            "AMD Radeon RX 7700 XT",
            0x1002,
            MemoryModel::Discrete,
            12 * GIB,
            Reading::Value(GIB),
            ProcessData::Unavailable(UnavailableReason::NotImplemented),
        )]);
        assert_eq!(
            process_memory_hover_text(&amd.adapters[0]),
            "Dedicated GPU memory used by this process"
        );
        assert_eq!(
            process_counter_description(&amd.adapters[0]),
            "Dedicated Usage"
        );

        let intel = AppSnapshot::ready(vec![adapter_snapshot(
            "Intel(R) UHD Graphics 770",
            0x8086,
            MemoryModel::Unified,
            16 * GIB,
            Reading::Value(GIB),
            ProcessData::Unavailable(UnavailableReason::NotImplemented),
        )]);
        assert_eq!(
            process_memory_hover_text(&intel.adapters[0]),
            "Shared GPU memory used by this process"
        );
        assert_eq!(
            process_counter_description(&intel.adapters[0]),
            "Shared Usage"
        );

        let unknown = AppSnapshot::ready(vec![adapter_snapshot(
            "AMD Unknown Adapter",
            0x1002,
            MemoryModel::Unknown,
            8 * GIB,
            Reading::Value(GIB),
            ProcessData::Unavailable(UnavailableReason::NotImplemented),
        )]);
        assert!(process_memory_hover_text(&unknown.adapters[0]).contains("Dedicated Usage"));
        assert!(process_memory_hover_text(&unknown.adapters[0]).contains("Unknown"));
        assert!(process_counter_description(&unknown.adapters[0]).contains("Dedicated Usage"));
    }

    #[test]
    fn confirmation_policy_requires_confirmation_for_system_and_protected_processes() {
        const WINDOWS: &str = r"C:\Windows";
        let memory = Reading::Value(0);

        // Ordinary processes outside Windows: Shift+click bypasses the dialog.
        let ordinary = process_row(
            1,
            "chrome.exe",
            Some(r"C:\Apps\chrome.exe"),
            Some(10),
            memory,
        );
        assert!(!confirmation_required(&ordinary, true, WINDOWS));
        assert!(confirmation_required(&ordinary, false, WINDOWS));

        // Unknown non-protected path is not classified as a system process.
        let unknown_path = process_row(2, "chrome.exe", None, Some(10), memory);
        assert!(!confirmation_required(&unknown_path, true, WINDOWS));

        // Paths inside Windows always require confirmation, even with Shift.
        let system = process_row(
            3,
            "explorer.exe",
            Some(r"C:\Windows\explorer.exe"),
            Some(10),
            memory,
        );
        assert!(confirmation_required(&system, true, WINDOWS));
        assert!(confirmation_required(&system, false, WINDOWS));

        // Protected names always require confirmation, even outside Windows.
        let protected_unknown = process_row(4, "dwm.exe", None, Some(10), memory);
        assert!(confirmation_required(&protected_unknown, true, WINDOWS));
        let protected_outside =
            process_row(5, "dwm.exe", Some(r"C:\Temp\dwm.exe"), Some(10), memory);
        assert!(confirmation_required(&protected_outside, true, WINDOWS));

        // Names that merely resemble a protected process are ordinary.
        let helper = process_row(
            6,
            "dwm-helper.exe",
            Some(r"C:\Apps\dwm-helper.exe"),
            Some(10),
            memory,
        );
        assert!(!confirmation_required(&helper, true, WINDOWS));
    }

    #[test]
    fn batch_hog_targets_exclude_system_processes_and_missing_identity() {
        const WINDOWS: &str = r"C:\Windows";
        let rows = vec![
            process_row(
                1,
                "chrome.exe",
                Some(r"C:\Apps\chrome.exe"),
                Some(10),
                Reading::Value(1),
            ),
            process_row(
                2,
                "chrome.exe",
                Some(r"C:\Windows\chrome.exe"),
                Some(10),
                Reading::Value(1),
            ),
            process_row(
                3,
                "discord.exe",
                Some(r"C:\Users\user\AppData\discord.exe"),
                Some(10),
                Reading::Value(1),
            ),
            process_row(
                4,
                "firefox.exe",
                Some(r"C:\Apps\firefox.exe"),
                Some(10),
                Reading::Value(1),
            ),
            process_row(5, "spotify.exe", None, Some(10), Reading::Value(1)),
            process_row(
                6,
                "msedge.exe",
                Some(r"C:\Apps\msedge.exe"),
                None,
                Reading::Value(1),
            ),
        ];

        let targets = batch_hog_targets(&rows, WINDOWS);
        let pids: Vec<u32> = targets.iter().map(|row| row.pid).collect();
        assert_eq!(pids, vec![1, 3, 5]);
    }

    #[test]
    fn process_group_sum_marks_incomplete_and_unavailable_readings() {
        const GIB: u64 = 1024 * 1024 * 1024;
        assert_eq!(
            format_process_group_sum(ProcessMemoryAggregate::Complete(3 * GIB / 2)),
            "1.50 GiB"
        );
        assert_eq!(
            format_process_group_sum(ProcessMemoryAggregate::Partial {
                known: 3 * GIB / 2,
                missing: 2,
            }),
            "1.50 GiB+ (2 N/A)"
        );
        assert_eq!(
            format_process_group_sum(ProcessMemoryAggregate::Unavailable { missing: 2 }),
            "N/A"
        );
        assert!(
            process_group_sum_detail(ProcessMemoryAggregate::Partial {
                known: GIB,
                missing: 1,
            })
            .contains("not counted as zero")
        );
        assert!(
            process_group_sum_detail(ProcessMemoryAggregate::Unavailable { missing: 1 })
                .contains("not counted as zero")
        );
    }

    fn process_row(
        pid: u32,
        name: &str,
        path: Option<&str>,
        start_time: Option<u64>,
        memory: Reading<u64>,
    ) -> ProcessRow {
        ProcessRow {
            pid,
            name: Some(name.to_string()),
            path: path.map(str::to_string),
            start_time,
            memory,
            source: None,
        }
    }
}
