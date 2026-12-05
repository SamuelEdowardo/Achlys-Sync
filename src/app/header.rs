use super::theme::{action_cursor, danger_button, primary_button, Palette};
use super::{AchlysSyncApp, ActiveView};
use crate::state::session::{SessionPhase, SessionSnapshot};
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
                ui.horizontal(|ui| {
                    if let Some(ref logo) = self.brand_logo {
                        ui.add(egui::Image::new((logo.id(), egui::vec2(26.0, 26.0))));
                        ui.add_space(6.0);
                    }
                    ui.label(
                        egui::RichText::new("Achlys Sync")
                            .size(18.0)
                            .strong()
                            .color(pal.text_primary),
                    );
                    ui.add_space(12.0);

                    let (dot_color, status_text) = self.header_status_summary(pal, session_snap);
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                    ui.painter().circle_filled(rect.center(), 4.5, dot_color);
                    ui.label(
                        egui::RichText::new(status_text)
                            .size(13.0)
                            .color(pal.text_secondary),
                    );

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let settings_label = if self.active_view == ActiveView::Settings {
                            "Back to Mirror"
                        } else {
                            "Settings"
                        };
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

                        ui.add_space(6.0);

                        let is_streaming = matches!(
                            session_snap.phase,
                            SessionPhase::Active | SessionPhase::Starting(_)
                        );
                        if is_streaming {
                            if ui
                                .add(danger_button("Stop Mirroring", pal))
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                self.stop_mirroring();
                            }
                        } else {
                            let can_start = self.discovery.active_device.is_some()
                                && self.startup_warnings.is_empty()
                                && !matches!(session_snap.phase, SessionPhase::Stopping);
                            let resp = action_cursor(
                                ui.add_enabled(can_start, primary_button("Start Mirroring", pal)),
                                can_start,
                            );
                            if resp.clicked() {
                                self.start_mirroring_active_device(ctx);
                            }
                        }

                        ui.add_space(6.0);

                        let refresh_label = if self.manual_scanning {
                            "Scanning..."
                        } else {
                            "Refresh"
                        };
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
                    });
                });
            });
    }

    fn header_status_summary(
        &self,
        pal: &Palette,
        session_snap: &SessionSnapshot,
    ) -> (egui::Color32, String) {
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
