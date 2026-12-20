use crate::audio::{AudioEngine, DeviceInventory, RoutingSpec};
use crate::config::{AppConfig, PRESETS, PresetId};
use crate::dsp::{
    FrameOutcome, TELEMETRY_HISTORY, TelemetrySnapshot, bandwidth_for_bitrate,
};
use crate::tray::{TrayCommand, TrayController};
use eframe::egui::{
    self, Align, Color32, CornerRadius, CursorIcon, FontId, Frame, Key, Layout, Margin, Rect,
    RichText, Sense, Stroke, StrokeKind, Vec2, ViewportCommand,
    style::HandleShape,
};
use std::time::{Duration, Instant};

const VB_CABLE_URL: &str = "https://vb-audio.com/Cable/";
const SAVE_DEBOUNCE: Duration = Duration::from_millis(400);

// Pure AMOLED black hardware faceplate palette — semantic signal colors only
const BG_CHASSIS: Color32 = Color32::BLACK;
const BG_SURFACE: Color32 = Color32::from_rgb(11, 13, 16);
const BG_HOVER: Color32 = Color32::from_rgb(20, 23, 28);
const BG_ACTIVE: Color32 = Color32::from_rgb(28, 32, 39);
const BG_WELL: Color32 = Color32::from_rgb(5, 6, 8);
const HAIRLINE: Color32 = Color32::from_rgb(38, 42, 50);
const BORDER_ACTIVE: Color32 = Color32::from_rgb(98, 108, 124);
const FOCUS_RING: Color32 = Color32::from_rgb(220, 226, 236);

const TEXT_PRIMARY: Color32 = Color32::from_rgb(242, 244, 248);
const TEXT_SECONDARY: Color32 = Color32::from_rgb(168, 176, 190);
const TEXT_MUTED: Color32 = Color32::from_rgb(122, 131, 146);

const EMERALD: Color32 = Color32::from_rgb(34, 197, 94);
const EMERALD_BG: Color32 = Color32::from_rgb(7, 22, 13);
const EMERALD_HOVER: Color32 = Color32::from_rgb(11, 33, 20);
const EMERALD_PRESS: Color32 = Color32::from_rgb(5, 16, 9);
const EMERALD_BORDER: Color32 = Color32::from_rgb(30, 122, 66);

const AMBER: Color32 = Color32::from_rgb(245, 158, 11);
const AMBER_BG: Color32 = Color32::from_rgb(24, 16, 4);
const AMBER_BORDER: Color32 = Color32::from_rgb(158, 105, 16);

const CRIMSON: Color32 = Color32::from_rgb(239, 68, 68);
const CRIMSON_BG: Color32 = Color32::from_rgb(28, 7, 8);
const CRIMSON_HOVER: Color32 = Color32::from_rgb(40, 11, 12);
const CRIMSON_PRESS: Color32 = Color32::from_rgb(20, 5, 6);
const CRIMSON_BORDER: Color32 = Color32::from_rgb(197, 48, 48);

pub struct App999ms {
    config: AppConfig,
    inventory: DeviceInventory,
    audio: AudioEngine,
    tray: Option<TrayController>,
    enabled: bool,
    window_visible: bool,
    minimize_armed: bool,
    quitting: bool,
    config_dirty_since: Option<Instant>,
}

impl App999ms {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        apply_hardware_theme(&cc.egui_ctx);

        let mut config = AppConfig::load();
        let inventory = DeviceInventory::scan();

        // Auto-select VB-Cable output if unset or missing
        let saved_out_exists = config
            .output_device
            .as_deref()
            .is_some_and(|name| inventory.outputs.iter().any(|d| d.name == name));
        if !saved_out_exists && let Some(vb) = &inventory.vb_cable_output {
            config.output_device = Some(vb.clone());
        }

        // Auto-select physical microphone (never VB-Cable Output loop; prefer physical hardware over virtual cams)
        let saved_in_exists = config.input_device.as_deref().is_some_and(|name| {
            inventory
                .inputs
                .iter()
                .any(|d| d.name == name && !d.is_vb_cable)
        });
        if !saved_in_exists {
            config.input_device = inventory
                .inputs
                .iter()
                .find(|d| d.is_default && !d.is_virtual)
                .or_else(|| inventory.inputs.iter().find(|d| !d.is_virtual))
                .or_else(|| inventory.inputs.iter().find(|d| !d.is_vb_cable))
                .or_else(|| inventory.inputs.first())
                .map(|d| d.name.clone());
        }

        // Auto-select headphones for Live Monitor (avoid VB-Cable and HDMI displays when headsets/Realtek exist)
        let saved_mon_exists = config
            .monitor_device
            .as_deref()
            .is_some_and(|name| inventory.outputs.iter().any(|d| d.name == name));
        if !saved_mon_exists {
            config.monitor_device = inventory
                .outputs
                .iter()
                .find(|d| d.is_default && !d.is_virtual)
                .or_else(|| {
                    inventory.outputs.iter().find(|d| {
                        let l = d.name.to_ascii_lowercase();
                        !d.is_virtual
                            && (l.contains("headphone")
                                || l.contains("headset")
                                || l.contains("realtek")
                                || l.contains("speakers"))
                    })
                })
                .or_else(|| inventory.outputs.iter().find(|d| !d.is_vb_cable))
                .map(|d| d.name.clone());
        }

        let mut audio = AudioEngine::new(config.dsp, config.live_monitor);
        audio.reconfigure(&routing_from_config(&config));

        let tray = TrayController::new(cc.egui_ctx.clone());

        Self {
            config,
            inventory,
            audio,
            tray,
            enabled: false,
            window_visible: true,
            minimize_armed: true,
            quitting: false,
            config_dirty_since: None,
        }
    }

    fn mark_dirty(&mut self) {
        if self.config_dirty_since.is_none() {
            self.config_dirty_since = Some(Instant::now());
        }
    }

    fn flush_config_now(&mut self) {
        if self.config_dirty_since.take().is_some() {
            self.config.save();
        }
    }

    fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        self.audio.set_enabled(enabled);
        let preset_name = self.config.active_preset.spec().name;
        if let Some(tray) = self.tray.as_mut() {
            tray.sync_state(self.enabled, preset_name);
        }
    }

    fn refresh_devices(&mut self) {
        self.inventory = DeviceInventory::scan();

        let current_is_vb = self
            .config
            .output_device
            .as_deref()
            .is_some_and(|n| self.inventory.vb_cable_output.as_deref() == Some(n));
        if !current_is_vb && let Some(vb) = &self.inventory.vb_cable_output {
            self.config.output_device = Some(vb.clone());
            self.mark_dirty();
        }

        self.audio.reconfigure(&routing_from_config(&self.config));
        self.flush_config_now();
    }

    fn apply_primary_routing_change(&mut self) {
        self.audio.reconfigure(&routing_from_config(&self.config));
        self.mark_dirty();
        self.flush_config_now();
    }

    fn apply_monitor_change(&mut self) {
        self.audio
            .update_monitor(self.config.live_monitor, self.config.monitor_device.as_deref());
        self.mark_dirty();
        self.flush_config_now();
    }

    fn apply_preset(&mut self, id: PresetId) {
        self.config.active_preset = id;
        self.config.dsp = id.spec().settings;
        self.audio.set_dsp(self.config.dsp);
        self.mark_dirty();
        let name = id.spec().name;
        if let Some(tray) = self.tray.as_mut() {
            tray.sync_state(self.enabled, name);
        }
    }

    fn hide_to_tray(&mut self, ctx: &egui::Context) {
        self.flush_config_now();
        self.window_visible = false;
        if let Some(tray) = self.tray.as_mut() {
            tray.sync_state(self.enabled, self.config.active_preset.spec().name);
            tray.set_visible(true);
        }
        ctx.send_viewport_cmd(ViewportCommand::Visible(false));
    }

    fn show_from_tray(&mut self, ctx: &egui::Context) {
        self.window_visible = true;
        self.minimize_armed = false;
        if let Some(tray) = self.tray.as_ref() {
            tray.set_visible(false);
        }
        ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(ViewportCommand::Focus);
    }

    fn handle_tray_and_close(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting {
            self.quitting = true;
            if let Some(tray) = self.tray.as_ref() {
                tray.set_visible(false);
            }
            self.flush_config_now();
            self.audio.stop();
        }

        let minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        if !minimized {
            self.minimize_armed = true;
        } else if self.window_visible && self.minimize_armed && !self.quitting && self.tray.is_some()
        {
            self.hide_to_tray(ctx);
        }

        let mut cmds = Vec::new();
        if let Some(tray) = self.tray.as_ref() {
            while let Some(cmd) = tray.try_recv() {
                cmds.push(cmd);
            }
        }
        for cmd in cmds {
            match cmd {
                TrayCommand::ShowWindow => self.show_from_tray(ctx),
                TrayCommand::ToggleEffect => self.set_enabled(!self.enabled),
                TrayCommand::Quit => {
                    self.quitting = true;
                    if let Some(tray) = self.tray.as_ref() {
                        tray.set_visible(false);
                    }
                    self.flush_config_now();
                    self.audio.stop();
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
            }
        }
    }
}

impl eframe::App for App999ms {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_tray_and_close(ctx);

        // Debounced disk persistence — zero disk I/O jitter while dragging sliders
        if let Some(since) = self.config_dirty_since
            && since.elapsed() >= SAVE_DEBOUNCE
        {
            self.config.save();
            self.config_dirty_since = None;
        }

        // Only run 30 Hz telemetry repaints while visible and not minimized to taskbar
        let minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        if self.window_visible && !minimized {
            ctx.request_repaint_after(Duration::from_millis(33));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        // Quick Spacebar toggle when the window is focused and no text/combo is active
        if !ctx.egui_wants_keyboard_input() && ctx.input(|i| i.key_pressed(Key::Space)) {
            self.set_enabled(!self.enabled);
        }

        let telemetry = self.audio.telemetry();

        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(BG_CHASSIS)
                    .inner_margin(Margin::symmetric(14, 10)),
            )
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 5.0);

                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if self.inventory.vb_cable_output.is_none() {
                            self.render_vb_cable_banner(ui);
                        }

                        self.render_master_switch(ui, &telemetry);
                        self.render_telemetry_scope(ui, &telemetry);

                        draw_hairline(ui);
                        self.render_presets(ui);

                        draw_hairline(ui);
                        self.render_parameters(ui);

                        draw_hairline(ui);
                        self.render_routing_section(ui);

                        if let Some(err) = self.audio.runtime_error() {
                            render_error_strip(ui, &err);
                        }
                    });
            });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if let Some(tray) = self.tray.as_ref() {
            tray.set_visible(false);
        }
        self.config.save();
        self.audio.stop();
    }
}

impl App999ms {
    fn render_vb_cable_banner(&mut self, ui: &mut egui::Ui) {
        Frame::new()
            .fill(AMBER_BG)
            .stroke(Stroke::new(1.0, AMBER_BORDER))
            .corner_radius(CornerRadius::ZERO)
            .inner_margin(Margin::symmetric(10, 7))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("VB-Cable virtual mic not detected")
                            .size(12.0)
                            .strong()
                            .color(AMBER),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let refresh_btn = egui::Button::new(
                            RichText::new("Refresh").size(11.0).color(TEXT_PRIMARY),
                        )
                        .fill(BG_SURFACE)
                        .stroke(Stroke::new(1.0, HAIRLINE))
                        .corner_radius(CornerRadius::ZERO);
                        if ui
                            .add(refresh_btn)
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .clicked()
                        {
                            self.refresh_devices();
                        }

                        let dl_btn = egui::Button::new(
                            RichText::new("Download VB-Cable")
                                .size(11.0)
                                .strong()
                                .color(BG_CHASSIS),
                        )
                        .fill(AMBER)
                        .corner_radius(CornerRadius::ZERO);
                        if ui
                            .add(dl_btn)
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .clicked()
                        {
                            let _ = open::that(VB_CABLE_URL);
                        }
                    });
                });
                ui.add_space(2.0);
                ui.label(
                    RichText::new(
                        "1. Install VB-Cable  2. Click Refresh  3. Set Discord Input to \"CABLE Output\"",
                    )
                    .size(11.0)
                    .color(TEXT_PRIMARY),
                );
            });
    }

    fn render_master_switch(&mut self, ui: &mut egui::Ui, telemetry: &TelemetrySnapshot) {
        let width = ui.available_width();
        let height = 54.0;
        let (rect, response) =
            ui.allocate_exact_size(Vec2::new(width, height), Sense::click());
        let response = response.on_hover_cursor(CursorIcon::PointingHand);

        let hovered = response.hovered();
        let pressed = response.is_pointer_button_down_on();
        let focused = response.has_focus();

        let (fill, stroke_color, accent, title, subtitle) = if self.enabled {
            let fill = if pressed {
                CRIMSON_PRESS
            } else if hovered {
                CRIMSON_HOVER
            } else {
                CRIMSON_BG
            };
            let preset_name = self.config.active_preset.spec().name;
            let live_kbps = if telemetry.bitrate_kbps > 0.5 {
                telemetry.bitrate_kbps
            } else {
                self.config.dsp.bitrate_kbps
            };
            let bw_short = short_bandwidth(live_kbps);
            let sub = if self.config.dsp.buzz_pct > 0.5 {
                format!(
                    "{:.0}% loss · {:.0}k {} · {:.0}% buzz",
                    telemetry.effective_loss_pct,
                    live_kbps,
                    bw_short,
                    self.config.dsp.buzz_pct
                )
            } else {
                format!(
                    "{:.0}% loss · {:.0} kbps Opus ({})",
                    telemetry.effective_loss_pct,
                    live_kbps,
                    bw_short
                )
            };
            (
                fill,
                CRIMSON,
                CRIMSON,
                format!("DEGRADING · {preset_name}"),
                sub,
            )
        } else {
            let fill = if pressed {
                EMERALD_PRESS
            } else if hovered {
                EMERALD_HOVER
            } else {
                EMERALD_BG
            };
            (
                fill,
                EMERALD_BORDER,
                EMERALD,
                "CLEAN PASSTHROUGH".to_owned(),
                "48 kHz direct · click or press Space".to_owned(),
            )
        };

        let painter = ui.painter();
        painter.rect(
            rect,
            CornerRadius::ZERO,
            fill,
            Stroke::new(
                if focused { 2.0 } else { 1.0 },
                if focused { FOCUS_RING } else { stroke_color },
            ),
            StrokeKind::Inside,
        );

        let led_rect = Rect::from_min_size(
            rect.min + Vec2::new(11.0, 11.0),
            Vec2::new(4.0, height - 22.0),
        );
        painter.rect_filled(led_rect, CornerRadius::ZERO, accent);

        let text_clip = Rect::from_min_max(
            rect.min + Vec2::new(23.0, 4.0),
            egui::pos2(rect.max.x - 102.0, rect.max.y - 4.0),
        );
        let text_painter = painter.with_clip_rect(text_clip);
        text_painter.text(
            rect.min + Vec2::new(24.0, 11.0),
            egui::Align2::LEFT_TOP,
            title,
            FontId::proportional(13.5),
            TEXT_PRIMARY,
        );
        text_painter.text(
            rect.min + Vec2::new(24.0, 31.0),
            egui::Align2::LEFT_TOP,
            subtitle,
            FontId::monospace(10.8),
            TEXT_SECONDARY,
        );

        // 4-bar sharp signal meter inside the switch chassis
        let bars = self.config.dsp.signal_bars(self.enabled);
        let sig_rect = Rect::from_min_size(
            egui::pos2(rect.max.x - 92.0, rect.center().y - 8.5),
            Vec2::new(24.0, 17.0),
        );
        paint_signal_bars(painter, sig_rect, bars, self.enabled);

        // Sharp 90-degree rectangular hardware toggle switch
        let sw_w = 44.0;
        let sw_h = 22.0;
        let sw_rect = Rect::from_min_size(
            egui::pos2(rect.max.x - sw_w - 12.0, rect.center().y - sw_h * 0.5),
            Vec2::new(sw_w, sw_h),
        );
        painter.rect(
            sw_rect,
            CornerRadius::ZERO,
            BG_CHASSIS,
            Stroke::new(1.0, stroke_color),
            StrokeKind::Inside,
        );
        let knob_w = 18.0;
        let knob_x = if self.enabled {
            sw_rect.max.x - knob_w - 2.0
        } else {
            sw_rect.min.x + 2.0
        };
        let knob_rect = Rect::from_min_size(
            egui::pos2(knob_x, sw_rect.min.y + 2.0),
            Vec2::new(knob_w, sw_h - 4.0),
        );
        painter.rect_filled(knob_rect, CornerRadius::ZERO, accent);

        if response.clicked() {
            self.set_enabled(!self.enabled);
        }
    }

    fn render_telemetry_scope(&self, ui: &mut egui::Ui, telemetry: &TelemetrySnapshot) {
        Frame::new()
            .fill(BG_WELL)
            .stroke(Stroke::new(1.0, HAIRLINE))
            .corner_radius(CornerRadius::ZERO)
            .inner_margin(Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("MIC IN")
                            .font(FontId::monospace(10.0))
                            .color(TEXT_MUTED),
                    );
                    let db_label = if telemetry.input_db <= -58.0 {
                        "SILENT".to_owned()
                    } else {
                        format!("{:>4.0} dB", telemetry.input_db)
                    };
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(db_label)
                                .font(FontId::monospace(10.5))
                                .color(TEXT_SECONDARY),
                        );
                    });
                });

                let meter_w = ui.available_width();
                let (meter_rect, _) =
                    ui.allocate_exact_size(Vec2::new(meter_w, 7.0), Sense::hover());
                draw_level_meter(ui.painter(), meter_rect, telemetry.input_db);

                ui.add_space(5.0);

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("20 ms PACKET STREAM")
                            .font(FontId::monospace(10.0))
                            .color(TEXT_MUTED),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let codec_info = if self.enabled {
                            format!(
                                "{:.0}% drop · {}",
                                telemetry.effective_loss_pct, telemetry.bandwidth_label
                            )
                        } else {
                            "0% drop · Direct".to_owned()
                        };
                        ui.label(
                            RichText::new(codec_info)
                                .font(FontId::monospace(10.5))
                                .color(if self.enabled && telemetry.effective_loss_pct > 15.0 {
                                    CRIMSON
                                } else {
                                    TEXT_SECONDARY
                                }),
                        );
                    });
                });

                let spark_w = ui.available_width();
                let (spark_rect, _) =
                    ui.allocate_exact_size(Vec2::new(spark_w, 34.0), Sense::hover());
                draw_packet_sparkline(ui.painter(), spark_rect, telemetry);

                ui.add_space(2.0);
                // Height-coded legend matches bar heights for color-blind clarity
                ui.horizontal(|ui| {
                    legend_bar(ui, EMERALD, 10.0, "Delivered");
                    ui.add_space(6.0);
                    legend_bar(ui, AMBER, 6.5, "Opus PLC");
                    ui.add_space(6.0);
                    legend_bar(ui, CRIMSON, 3.0, "Dropped");
                });
            });
    }

    fn render_presets(&mut self, ui: &mut egui::Ui) {
        let current_spec = self.config.active_preset.spec();
        let is_modified = (self.config.dsp.packet_loss_pct - current_spec.settings.packet_loss_pct).abs() > 0.2
            || (self.config.dsp.burstiness_pct - current_spec.settings.burstiness_pct).abs() > 0.2
            || (self.config.dsp.jitter_ms - current_spec.settings.jitter_ms).abs() > 0.5
            || (self.config.dsp.bitrate_kbps - current_spec.settings.bitrate_kbps).abs() > 0.2
            || (self.config.dsp.buzz_pct - current_spec.settings.buzz_pct).abs() > 0.2;

        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Presets")
                    .size(12.5)
                    .strong()
                    .color(TEXT_PRIMARY),
            );
            if is_modified {
                ui.label(
                    RichText::new("modified")
                        .font(FontId::monospace(10.5))
                        .color(AMBER),
                );
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let reset_btn = egui::Button::new(
                    RichText::new("Reset")
                        .size(11.0)
                        .color(if is_modified { TEXT_PRIMARY } else { TEXT_MUTED }),
                )
                .fill(BG_SURFACE)
                .stroke(Stroke::new(1.0, HAIRLINE))
                .corner_radius(CornerRadius::ZERO);
                let resp = ui.add_enabled(is_modified, reset_btn);
                if is_modified && resp.hovered() {
                    ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                }
                if resp.clicked() {
                    let id = self.config.active_preset;
                    self.apply_preset(id);
                }
            });
        });

        let gap = 6.0;
        let avail = ui.available_width();
        let w3 = (avail - gap * 2.0) / 3.0;
        let w2 = (avail - gap) / 2.0;

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for spec in &PRESETS[..3] {
                if preset_button(
                    ui,
                    spec.name,
                    spec.settings.signal_bars(true),
                    spec.settings.severity_score(),
                    self.config.active_preset == spec.id,
                    self.enabled,
                    w3,
                ) {
                    self.apply_preset(spec.id);
                }
            }
        });

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for spec in &PRESETS[3..] {
                if preset_button(
                    ui,
                    spec.name,
                    spec.settings.signal_bars(true),
                    spec.settings.severity_score(),
                    self.config.active_preset == spec.id,
                    self.enabled,
                    w2,
                ) {
                    self.apply_preset(spec.id);
                }
            }
        });

        ui.label(
            RichText::new(current_spec.detail)
                .size(11.5)
                .color(TEXT_SECONDARY),
        );
    }

    fn render_parameters(&mut self, ui: &mut egui::Ui) {
        ui.label(
            RichText::new("Parameters")
                .size(12.5)
                .strong()
                .color(TEXT_PRIMARY),
        );

        let mut changed = false;
        changed |= fine_slider(
            ui,
            "Packet Loss",
            &mut self.config.dsp.packet_loss_pct,
            0.0..=65.0,
            |v| format!("{v:.0}%"),
            TEXT_PRIMARY,
        );
        changed |= fine_slider(
            ui,
            "Burstiness",
            &mut self.config.dsp.burstiness_pct,
            0.0..=100.0,
            |v| format!("{v:.0}%"),
            TEXT_PRIMARY,
        );
        changed |= fine_slider(
            ui,
            "Jitter",
            &mut self.config.dsp.jitter_ms,
            0.0..=250.0,
            |v| format!("{v:.0} ms"),
            TEXT_PRIMARY,
        );
        let bw_short = short_bandwidth(self.config.dsp.bitrate_kbps);
        changed |= fine_slider(
            ui,
            "Opus Bitrate",
            &mut self.config.dsp.bitrate_kbps,
            6.0..=32.0,
            |v| format!("{v:.0} kbps ({bw_short})"),
            TEXT_PRIMARY,
        );
        let buzz_col = if self.config.dsp.buzz_pct >= 65.0 && self.enabled {
            CRIMSON
        } else if self.config.dsp.buzz_pct > 0.5 && self.enabled {
            AMBER
        } else {
            TEXT_PRIMARY
        };
        changed |= fine_slider(
            ui,
            "Background Buzz",
            &mut self.config.dsp.buzz_pct,
            0.0..=100.0,
            |v| format!("{v:.0}%"),
            buzz_col,
        );

        if changed {
            self.config.dsp = self.config.dsp.clamped();
            self.audio.set_dsp(self.config.dsp);
            self.mark_dirty();
        }
    }

    fn render_routing_section(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Audio Routing")
                    .size(12.5)
                    .strong()
                    .color(TEXT_PRIMARY),
            );
            let status = self.audio.status();
            let route_badge = if status.running {
                match (status.active_output.is_some(), status.active_monitor.is_some()) {
                    (true, true) => ("STREAMING + MON", EMERALD),
                    (true, false) => ("STREAMING", EMERALD),
                    (false, true) => ("MONITOR ONLY", AMBER),
                    (false, false) => ("MIC ONLY", AMBER),
                }
            } else {
                ("STOPPED", TEXT_MUTED)
            };
            ui.label(
                RichText::new(route_badge.0)
                    .font(FontId::monospace(10.0))
                    .color(route_badge.1),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let btn = egui::Button::new(
                    RichText::new("Refresh").size(11.0).color(TEXT_SECONDARY),
                )
                .fill(BG_SURFACE)
                .stroke(Stroke::new(1.0, HAIRLINE))
                .corner_radius(CornerRadius::ZERO);
                if ui
                    .add(btn)
                    .on_hover_cursor(CursorIcon::PointingHand)
                    .clicked()
                {
                    self.refresh_devices();
                }
            });
        });

        let mut primary_changed = false;
        let mut monitor_changed = false;
        let label_w = 106.0;
        let combo_w = (ui.available_width() - label_w - 8.0).max(150.0);

        ui.horizontal(|ui| {
            left_label(ui, label_w, "Microphone", TEXT_SECONDARY);
            let selected = self
                .config
                .input_device
                .as_deref()
                .unwrap_or("System Default");
            egui::ComboBox::from_id_salt("mic_input_combo")
                .width(combo_w)
                .selected_text(truncate_label(selected, 38))
                .show_ui(ui, |ui| {
                    for dev in &self.inventory.inputs {
                        if dev.is_vb_cable {
                            continue;
                        }
                        let label = if dev.is_default {
                            format!("{} (Default)", dev.name)
                        } else {
                            dev.name.clone()
                        };
                        let is_sel = self.config.input_device.as_deref() == Some(&dev.name);
                        if ui.selectable_label(is_sel, label).clicked() {
                            self.config.input_device = Some(dev.name.clone());
                            primary_changed = true;
                        }
                    }
                });
        });

        ui.horizontal(|ui| {
            left_label(ui, label_w, "Virtual Mic Out", TEXT_SECONDARY);
            let selected = self
                .config
                .output_device
                .as_deref()
                .unwrap_or("None (select CABLE Input)");
            egui::ComboBox::from_id_salt("virtual_out_combo")
                .width(combo_w)
                .selected_text(truncate_label(selected, 38))
                .show_ui(ui, |ui| {
                    for dev in &self.inventory.outputs {
                        let label = if dev.is_vb_cable {
                            format!("{} [VB-Cable]", dev.name)
                        } else if dev.is_default {
                            format!("{} (Default)", dev.name)
                        } else {
                            dev.name.clone()
                        };
                        let is_sel = self.config.output_device.as_deref() == Some(&dev.name);
                        if ui.selectable_label(is_sel, label).clicked() {
                            self.config.output_device = Some(dev.name.clone());
                            primary_changed = true;
                        }
                    }
                });
        });

        ui.horizontal(|ui| {
            let prev_mon = self.config.live_monitor;
            ui.allocate_ui_with_layout(
                Vec2::new(label_w, 20.0),
                Layout::left_to_right(Align::Center),
                |ui| {
                    ui.set_min_width(label_w);
                    ui.checkbox(
                        &mut self.config.live_monitor,
                        RichText::new("Live Monitor").size(12.0).color(TEXT_PRIMARY),
                    )
                    .on_hover_text(
                        "Hear your degraded voice live in headphones (hot-swaps without cutting Discord)",
                    );
                },
            );
            if self.config.live_monitor != prev_mon {
                monitor_changed = true;
            }

            ui.add_enabled_ui(self.config.live_monitor, |ui| {
                let selected = self
                    .config
                    .monitor_device
                    .as_deref()
                    .unwrap_or("Select Headphones");
                egui::ComboBox::from_id_salt("monitor_out_combo")
                    .width(combo_w)
                    .selected_text(truncate_label(selected, 38))
                    .show_ui(ui, |ui| {
                        for dev in &self.inventory.outputs {
                            if dev.is_vb_cable {
                                continue;
                            }
                            let label = if dev.is_default {
                                format!("{} (Default)", dev.name)
                            } else {
                                dev.name.clone()
                            };
                            let is_sel =
                                self.config.monitor_device.as_deref() == Some(&dev.name);
                            if ui.selectable_label(is_sel, label).clicked() {
                                self.config.monitor_device = Some(dev.name.clone());
                                monitor_changed = true;
                            }
                        }
                    });
            });
        });

        if primary_changed {
            self.apply_primary_routing_change();
        } else if monitor_changed {
            self.apply_monitor_change();
        }
    }
}

fn short_bandwidth(bitrate_kbps: f32) -> &'static str {
    match bandwidth_for_bitrate(bitrate_kbps) {
        opus1::Bandwidth::Narrowband => "NB",
        opus1::Bandwidth::Mediumband => "MB",
        opus1::Bandwidth::Wideband => "WB",
        _ => "SWB",
    }
}

fn routing_from_config(cfg: &AppConfig) -> RoutingSpec {
    RoutingSpec {
        input_device: cfg.input_device.clone(),
        output_device: cfg.output_device.clone(),
        monitor_device: cfg.monitor_device.clone(),
        live_monitor: cfg.live_monitor,
    }
}

fn apply_hardware_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = BG_CHASSIS;
    visuals.panel_fill = BG_CHASSIS;
    visuals.extreme_bg_color = BG_WELL;
    visuals.faint_bg_color = BG_SURFACE;
    visuals.window_corner_radius = CornerRadius::ZERO;
    visuals.menu_corner_radius = CornerRadius::ZERO;
    visuals.window_stroke = Stroke::new(1.0, HAIRLINE);
    visuals.handle_shape = HandleShape::Rect { aspect_ratio: 0.45 };
    visuals.slider_trailing_fill = true;

    visuals.widgets.noninteractive.corner_radius = CornerRadius::ZERO;
    visuals.widgets.noninteractive.bg_fill = BG_SURFACE;
    visuals.widgets.noninteractive.weak_bg_fill = BG_SURFACE;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, HAIRLINE);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);

    visuals.widgets.inactive.corner_radius = CornerRadius::ZERO;
    visuals.widgets.inactive.bg_fill = BG_SURFACE;
    visuals.widgets.inactive.weak_bg_fill = BG_SURFACE;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(52, 58, 68));
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.inactive.expansion = 0.0;

    visuals.widgets.hovered.corner_radius = CornerRadius::ZERO;
    visuals.widgets.hovered.bg_fill = BG_HOVER;
    visuals.widgets.hovered.weak_bg_fill = BG_HOVER;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, BORDER_ACTIVE);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.hovered.expansion = 0.0;

    visuals.widgets.active.corner_radius = CornerRadius::ZERO;
    visuals.widgets.active.bg_fill = BG_ACTIVE;
    visuals.widgets.active.weak_bg_fill = BG_ACTIVE;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0, TEXT_SECONDARY);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.active.expansion = 0.0;

    visuals.widgets.open.corner_radius = CornerRadius::ZERO;
    visuals.widgets.open.bg_fill = BG_HOVER;
    visuals.widgets.open.weak_bg_fill = BG_HOVER;
    visuals.widgets.open.bg_stroke = Stroke::new(1.0, BORDER_ACTIVE);
    visuals.widgets.open.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.open.expansion = 0.0;

    visuals.selection.bg_fill = Color32::from_rgb(38, 46, 58);
    visuals.selection.stroke = Stroke::new(1.0, TEXT_PRIMARY);
    ctx.set_visuals(visuals);
}

fn draw_hairline(ui: &mut egui::Ui) {
    ui.add_space(2.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
    ui.painter().rect_filled(rect, CornerRadius::ZERO, HAIRLINE);
    ui.add_space(2.0);
}

fn paint_signal_bars(painter: &egui::Painter, rect: Rect, bars: u8, lagging: bool) {
    let count = 4usize;
    let gap = 2.0;
    let bar_w = (rect.width() - gap * (count as f32 - 1.0)) / count as f32;
    let lit_color = if !lagging {
        EMERALD
    } else if bars >= 2 {
        AMBER
    } else {
        CRIMSON
    };
    let dim_color = Color32::from_rgb(36, 40, 48);

    for i in 0..count {
        let frac = (i + 1) as f32 / count as f32;
        let h = (rect.height() * (0.28 + 0.72 * frac)).round();
        let x = rect.min.x + i as f32 * (bar_w + gap);
        let r = Rect::from_min_size(egui::pos2(x, rect.max.y - h), Vec2::new(bar_w, h));
        let col = if (i as u8) < bars { lit_color } else { dim_color };
        painter.rect_filled(r, CornerRadius::ZERO, col);
    }
}

fn draw_level_meter(painter: &egui::Painter, rect: Rect, db: f32) {
    painter.rect_filled(rect, CornerRadius::ZERO, Color32::from_rgb(16, 19, 24));
    let norm = ((db + 60.0) / 60.0).clamp(0.0, 1.0);
    if norm <= 0.005 {
        return;
    }
    let fill_w = rect.width() * norm;
    let fill_rect = Rect::from_min_size(rect.min, Vec2::new(fill_w, rect.height()));
    let color = if db > -6.0 {
        CRIMSON
    } else if db > -18.0 {
        AMBER
    } else {
        EMERALD
    };
    painter.rect_filled(fill_rect, CornerRadius::ZERO, color);
}

fn draw_packet_sparkline(painter: &egui::Painter, rect: Rect, telemetry: &TelemetrySnapshot) {
    painter.rect_filled(rect, CornerRadius::ZERO, BG_CHASSIS);
    painter.rect_stroke(
        rect,
        CornerRadius::ZERO,
        Stroke::new(1.0, Color32::from_rgb(28, 32, 38)),
        StrokeKind::Inside,
    );

    let inner = rect.shrink2(Vec2::new(4.0, 4.0));
    let slot_w = inner.width() / TELEMETRY_HISTORY as f32;
    let bar_w = (slot_w - 1.2).max(1.5);

    for i in 0..TELEMETRY_HISTORY {
        let idx = (telemetry.recent_head + i) % TELEMETRY_HISTORY;
        let outcome = telemetry.recent_frames[idx];
        let x = inner.min.x + i as f32 * slot_w;

        let (height_frac, color) = match outcome {
            FrameOutcome::Clean => (0.28, Color32::from_rgb(28, 122, 65)),
            FrameOutcome::Delivered => (0.92, EMERALD),
            FrameOutcome::Concealed => (0.56, AMBER),
            FrameOutcome::Dropped => (0.20, CRIMSON),
        };
        let h = (inner.height() * height_frac).max(2.0);
        let bar_rect = Rect::from_min_size(egui::pos2(x, inner.max.y - h), Vec2::new(bar_w, h));
        painter.rect_filled(bar_rect, CornerRadius::ZERO, color);
    }
}

fn legend_bar(ui: &mut egui::Ui, color: Color32, height: f32, label: &str) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(4.0, 10.0), Sense::hover());
    let bar = Rect::from_min_size(
        egui::pos2(rect.min.x, rect.max.y - height),
        Vec2::new(4.0, height),
    );
    ui.painter().rect_filled(bar, CornerRadius::ZERO, color);
    ui.label(RichText::new(label).size(10.5).color(TEXT_MUTED));
}

fn left_label(ui: &mut egui::Ui, width: f32, text: &str, color: Color32) {
    ui.allocate_ui_with_layout(
        Vec2::new(width, 20.0),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.set_min_width(width);
            ui.label(RichText::new(text).size(12.0).color(color));
        },
    );
}

fn preset_button(
    ui: &mut egui::Ui,
    name: &str,
    bars: u8,
    severity: f32,
    selected: bool,
    lagging: bool,
    width: f32,
) -> bool {
    let height = 30.0;
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, height), Sense::click());
    let response = response.on_hover_cursor(CursorIcon::PointingHand);
    let hovered = response.hovered();
    let pressed = response.is_pointer_button_down_on();
    let focused = response.has_focus();

    let (bg, border, text_col) = if selected {
        if lagging {
            (
                if pressed { CRIMSON_PRESS } else { CRIMSON_BG },
                CRIMSON,
                TEXT_PRIMARY,
            )
        } else {
            (
                if pressed { BG_SURFACE } else { BG_HOVER },
                Color32::from_rgb(176, 186, 200),
                TEXT_PRIMARY,
            )
        }
    } else if pressed {
        (BG_WELL, BORDER_ACTIVE, TEXT_PRIMARY)
    } else if hovered {
        (BG_HOVER, BORDER_ACTIVE, TEXT_PRIMARY)
    } else {
        (BG_SURFACE, HAIRLINE, TEXT_SECONDARY)
    };

    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::ZERO,
        bg,
        Stroke::new(
            if focused { 1.5 } else { 1.0 },
            if focused { FOCUS_RING } else { border },
        ),
        StrokeKind::Inside,
    );

    let glyph_x = rect.min.x + 8.0;
    let glyph_bottom = rect.center().y + 5.0;
    let glyph_color = if severity < 0.25 {
        EMERALD
    } else if severity < 0.65 {
        AMBER
    } else {
        CRIMSON
    };
    for i in 0..3 {
        let gh = 4.0 + i as f32 * 3.0;
        let gx = glyph_x + i as f32 * 3.5;
        let gr = Rect::from_min_size(egui::pos2(gx, glyph_bottom - gh), Vec2::new(2.2, gh));
        let col = if (i as u8) < bars {
            glyph_color
        } else if bars == 0 && i == 0 {
            Color32::from_rgb(172, 46, 50)
        } else {
            Color32::from_rgb(42, 47, 56)
        };
        painter.rect_filled(gr, CornerRadius::ZERO, col);
    }

    painter.text(
        egui::pos2(rect.min.x + 23.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        name,
        FontId::proportional(11.5),
        text_col,
    );

    response.clicked()
}

fn fine_slider<F: Fn(f32) -> String>(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    format_val: F,
    val_color: Color32,
) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        left_label(ui, 106.0, label, TEXT_SECONDARY);
        let slider_w = (ui.available_width() - 104.0).max(90.0);
        ui.spacing_mut().slider_width = slider_w;
        if ui
            .add(
                egui::Slider::new(value, range)
                    .show_value(false)
                    .handle_shape(HandleShape::Rect { aspect_ratio: 0.45 }),
            )
            .changed()
        {
            changed = true;
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(
                RichText::new(format_val(*value))
                    .font(FontId::monospace(11.0))
                    .color(val_color),
            );
        });
    });
    changed
}

fn render_error_strip(ui: &mut egui::Ui, message: &str) {
    Frame::new()
        .fill(CRIMSON_BG)
        .stroke(Stroke::new(1.0, CRIMSON_BORDER))
        .corner_radius(CornerRadius::ZERO)
        .inner_margin(Margin::symmetric(9, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(message).size(11.5).color(CRIMSON));
        });
}

fn truncate_label(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}…")
    } else {
        collected
    }
}
