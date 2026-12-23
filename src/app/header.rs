use super::theme::{action_cursor, danger_button, primary_button, Palette};
use super::{AchlysSyncApp, ActiveView};
use crate::state::backend::{SessionPhase, SessionSnapshot};
use eframe::egui;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HeaderVisualState {
    Live,
    Transitioning,
    ConnectedIdle,
    Disconnected,
}

impl HeaderVisualState {
    pub(super) fn logo_tint(self) -> egui::Color32 {
        match self {
            Self::Live => egui::Color32::WHITE,
            Self::ConnectedIdle => egui::Color32::from_rgba_unmultiplied(230, 232, 240, 215),
            Self::Transitioning => egui::Color32::from_rgba_unmultiplied(215, 220, 228, 200),
            Self::Disconnected => egui::Color32::from_rgba_unmultiplied(150, 155, 165, 95),
        }
    }
}

pub(super) fn resolve_header_visual_state(
    phase: &SessionPhase,
    is_ios: bool,
    device_connected: bool,
) -> HeaderVisualState {
    match phase {
        SessionPhase::Active => {
            if is_ios && !device_connected {
                HeaderVisualState::Disconnected
            } else {
                HeaderVisualState::Live
            }
        }
        SessionPhase::Starting(_) | SessionPhase::Stopping => HeaderVisualState::Transitioning,
        SessionPhase::Error(_) => HeaderVisualState::Disconnected,
        SessionPhase::Idle => {
            if device_connected {
                HeaderVisualState::ConnectedIdle
            } else {
                HeaderVisualState::Disconnected
            }
        }
    }
}

impl AchlysSyncApp {
    pub(super) fn header_visual_state(&self, session_snap: &SessionSnapshot) -> HeaderVisualState {
        let is_ios = self.session.is_ios();
        let connected = if is_ios {
            self.active_ios_device().is_some()
        } else {
            self.discovery.active_device.is_some()
        };
        resolve_header_visual_state(&session_snap.phase, is_ios, connected)
    }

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
                let visual_state = self.header_visual_state(session_snap);
                let (dot_color, status_text) =
                    self.header_status_summary(pal, session_snap, visual_state);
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
                let logo_tint = visual_state.logo_tint();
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
        visual_state: HeaderVisualState,
    ) -> (egui::Color32, String) {
        if self.session.is_ios() {
            return match visual_state {
                HeaderVisualState::Live => (pal.status_ok, "Mirroring live (iPhone USB)".into()),
                HeaderVisualState::Transitioning => {
                    if matches!(session_snap.phase, SessionPhase::Stopping) {
                        (pal.status_warn, "Stopping stream".into())
                    } else {
                        (pal.status_warn, "Connecting iPhone".into())
                    }
                }
                HeaderVisualState::ConnectedIdle => {
                    (pal.status_ok, "iPhone connected (USB)".into())
                }
                HeaderVisualState::Disconnected => {
                    if matches!(
                        session_snap.phase,
                        SessionPhase::Error(_) | SessionPhase::Active
                    ) {
                        (pal.status_err, "iPhone disconnected".into())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_visual_state_syncs_logo_and_status_for_ios_and_android() {
        assert_eq!(
            resolve_header_visual_state(&SessionPhase::Active, true, true),
            HeaderVisualState::Live
        );
        assert_eq!(
            resolve_header_visual_state(&SessionPhase::Active, true, false),
            HeaderVisualState::Disconnected
        );
        assert_eq!(
            resolve_header_visual_state(&SessionPhase::Idle, true, true),
            HeaderVisualState::ConnectedIdle
        );
        assert_eq!(
            resolve_header_visual_state(&SessionPhase::Idle, true, false),
            HeaderVisualState::Disconnected
        );
        assert_eq!(
            resolve_header_visual_state(&SessionPhase::Error("lost".into()), true, true),
            HeaderVisualState::Disconnected
        );
        assert_eq!(
            resolve_header_visual_state(&SessionPhase::Starting("tunnel".into()), true, true),
            HeaderVisualState::Transitioning
        );
        // Android Active stays Live even if discovery snapshot hasn't refreshed.
        assert_eq!(
            resolve_header_visual_state(&SessionPhase::Active, false, false),
            HeaderVisualState::Live
        );
        assert_eq!(HeaderVisualState::Live.logo_tint(), egui::Color32::WHITE);
        assert_eq!(HeaderVisualState::Disconnected.logo_tint().a(), 95);
        assert!(HeaderVisualState::ConnectedIdle.logo_tint().a() > 200);
    }
}
