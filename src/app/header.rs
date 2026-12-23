use super::theme::{action_cursor, danger_button, primary_button, Palette};
use super::{AchlysSyncApp, ActiveView};
use crate::state::backend::{SessionPhase, SessionSnapshot};
use eframe::egui;

impl AchlysSyncApp {
    pub(super) fn render_header(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        pal: &Palette,
        session_snap: &SessionSnapshot,
    ) {
        egui::Panel::top("header_bar")
            .frame(
                egui::Frame::new()
                    .fill(pal.panel)
                    .inner_margin(egui::Margin::symmetric(14, 10))
                    .stroke(egui::Stroke::new(1.0, pal.border)),
            )
            .show(ui, |ui| {
                let (dot_color, status_text) = self.header_status_summary(pal, session_snap);
                let is_streaming = matches!(
                    session_snap.phase,
                    SessionPhase::Active | SessionPhase::Starting(_)
                );
                let settings_label = if self.active_view == ActiveView::Settings {
                    "Back to Mirror"
                } else {
                    "Settings"
                };
                let refresh_label = if self.manual_scanning {
                    "Scanning..."
                } else {
                    "Refresh"
                };

                let brand_logo_id = self.brand_logo.as_ref().map(|logo| logo.id());
                let logo_tint = match &session_snap.phase {
                    SessionPhase::Active => egui::Color32::WHITE,
                    SessionPhase::Starting(_) | SessionPhase::Stopping => {
                        egui::Color32::from_rgba_unmultiplied(215, 220, 228, 175)
                    }
                    SessionPhase::Idle | SessionPhase::Error(_) => {
                        egui::Color32::from_rgba_unmultiplied(150, 155, 165, 95)
                    }
                };
                let render_brand_and_status = |ui: &mut egui::Ui| {
                    if let Some(logo_id) = brand_logo_id {
                        ui.add(egui::Image::new((logo_id, egui::vec2(26.0, 26.0))).tint(logo_tint));
                        ui.add_space(6.0);
                    }
                    ui.label(
                        egui::RichText::new("Achlys Sync")
                            .size(18.0)
                            .strong()
                            .color(pal.text_primary),
                    );
                    ui.add_space(10.0);
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                    ui.painter().circle_filled(rect.center(), 4.5, dot_color);
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(&status_text)
                                .size(13.0)
                                .color(pal.text_secondary),
                        )
                        .wrap(),
                    );
                };

                let render_actions_rtl = |app: &mut Self, ui: &mut egui::Ui| {
                    if ui
                        .button(settings_label)
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        app.active_view = match app.active_view {
                            ActiveView::Dashboard => ActiveView::Settings,
                            ActiveView::Settings => ActiveView::Dashboard,
                        };
                    }

                    ui.add_space(6.0);

                    if is_streaming {
                        if ui
                            .add(danger_button("Stop Mirroring", pal))
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        {
                            app.stop_mirroring();
                        }
                    } else {
                        let can_start = app.can_start_active_device()
                            && !matches!(session_snap.phase, SessionPhase::Stopping);
                        let resp = action_cursor(
                            ui.add_enabled(can_start, primary_button("Start Mirroring", pal)),
                            can_start,
                        );
                        if resp.clicked() {
                            app.start_mirroring_active_device(ctx);
                        }
                    }

                    ui.add_space(6.0);

                    let scan_enabled = !app.manual_scanning;
                    let resp = action_cursor(
                        ui.add_enabled(scan_enabled, egui::Button::new(refresh_label))
                            .on_hover_text(
                                "Re-scan USB, Wi-Fi, Bluetooth links and measure latency",
                            ),
                        scan_enabled,
                    );
                    if resp.clicked() {
                        app.trigger_device_refresh(ctx.clone(), true, true);
                    }
                };

                if ui.available_width() >= 900.0 {
                    ui.horizontal(|ui| {
                        render_brand_and_status(ui);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            render_actions_rtl(self, ui);
                        });
                    });
                } else {
                    ui.vertical(|ui| {
                        ui.horizontal_wrapped(|ui| {
                            render_brand_and_status(ui);
                        });
                        ui.horizontal_wrapped(|ui| {
                            let scan_enabled = !self.manual_scanning;
                            let resp = action_cursor(
                                ui.add_enabled(scan_enabled, egui::Button::new(refresh_label))
                                    .on_hover_text(
                                        "Re-scan USB, Wi-Fi, Bluetooth links and measure latency",
                                    ),
                                scan_enabled,
                            );
                            if resp.clicked() {
                                self.trigger_device_refresh(ctx.clone(), true, true);
                            }

                            if is_streaming {
                                if ui
                                    .add(danger_button("Stop Mirroring", pal))
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    self.stop_mirroring();
                                }
                            } else {
                                let can_start = self.can_start_active_device()
                                    && !matches!(session_snap.phase, SessionPhase::Stopping);
                                let resp = action_cursor(
                                    ui.add_enabled(
                                        can_start,
                                        primary_button("Start Mirroring", pal),
                                    ),
                                    can_start,
                                );
                                if resp.clicked() {
                                    self.start_mirroring_active_device(ctx);
                                }
                            }

                            if ui
                                .button(settings_label)
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                self.active_view = match self.active_view {
                                    ActiveView::Dashboard => ActiveView::Settings,
                                    ActiveView::Settings => ActiveView::Dashboard,
                                };
                            }
                        });
                    });
                }
            });
    }

    fn header_status_summary(
        &self,
        pal: &Palette,
        session_snap: &SessionSnapshot,
    ) -> (egui::Color32, String) {
        if self.session.is_ios() {
            return match &session_snap.phase {
                SessionPhase::Active => (pal.status_ok, "Mirroring live (iPhone USB)".into()),
                SessionPhase::Starting(_) => (pal.status_warn, "Connecting iPhone".into()),
                SessionPhase::Stopping => (pal.status_warn, "Stopping stream".into()),
                SessionPhase::Error(_) => (pal.status_err, "iPhone disconnected".into()),
                SessionPhase::Idle => {
                    if self.active_ios_device().is_some() {
                        (pal.status_ok, "iPhone connected (USB)".into())
                    } else {
                        (pal.status_err, "No iPhone detected".into())
                    }
                }
            };
        }
        match &session_snap.phase {
            SessionPhase::Active => {
                if session_snap.metrics.multi_link_active {
                    (
                        pal.status_ok,
                        "Mirroring live (Dual-Link: USB Video + Wi-Fi Audio)".into(),
                    )
                } else {
                    (
                        pal.status_ok,
                        format!(
                            "Mirroring live ({})",
                            session_snap.metrics.transport_type.label()
                        ),
                    )
                }
            }
            SessionPhase::Starting(_) => (pal.status_warn, "Connecting stream".into()),
            SessionPhase::Stopping => (pal.status_warn, "Stopping stream".into()),
            SessionPhase::Error(_) => (pal.status_err, "Session error".into()),
            SessionPhase::Idle => {
                if let Some(ref dev) = self.discovery.active_device {
                    if dev.usb_serial.is_some()
                        && dev.wifi_serial.is_some()
                        && dev.bt_pan_serial.is_some()
                    {
                        (
                            pal.status_ok,
                            "Tri-Link ready (USB + Wi-Fi + BT PAN)".into(),
                        )
                    } else if dev.has_concurrent_offload_pair() {
                        (
                            pal.status_ok,
                            "Dual-Link Offload ready (USB + Wi-Fi)".into(),
                        )
                    } else if dev.has_dual_transport() {
                        (pal.status_ok, dev.transport_label())
                    } else {
                        (
                            pal.status_ok,
                            format!("{} connected", dev.connection_type.label()),
                        )
                    }
                } else if self.discovery.unauthorized_serial.is_some() {
                    (pal.status_warn, "RSA authorization pending".into())
                } else {
                    (pal.text_secondary, "No device detected".into())
                }
            }
        }
    }
}
