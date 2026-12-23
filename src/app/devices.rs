use super::theme::{action_cursor, card_frame, primary_button, Palette};
use super::AchlysSyncApp;
use crate::adb::{
    zeroize_string, AndroidDeviceInfo, MdnsAdbService, MdnsServiceKind, PreferredTransport,
};
use crate::state::backend::{SessionPhase, SessionSnapshot, TransportKind};
use eframe::egui;

impl AchlysSyncApp {
    pub(super) fn render_device_panel(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        pal: &Palette,
        session_snap: &SessionSnapshot,
    ) {
        ui.label(
            egui::RichText::new("Device Connection")
                .size(15.0)
                .strong()
                .color(pal.text_primary),
        );
        ui.add_space(8.0);

        if let Some(err) = self.adb_error.clone() {
            card_frame(pal, pal.status_err, 10).show(ui, |ui| {
                ui.colored_label(pal.status_err, format!("ADB error: {err}"));
                ui.add_space(4.0);
                if ui
                    .button("Retry Scan")
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    self.trigger_device_refresh(ctx.clone(), true, true);
                }
            });
            ui.add_space(10.0);
        }

        let unauthorized_serial = self.discovery.unauthorized_serial.clone();
        let offline_serial = self.discovery.offline_serial.clone();

        if let Some(dev) = self.discovery.active_device.clone() {
            self.render_active_device_card(ui, ctx, pal, &dev, session_snap);
        } else if let Some(unauth_serial) = unauthorized_serial {
            self.render_unauthorized_card(ui, ctx, pal, &unauth_serial);
        } else if let Some(offline_serial) = offline_serial {
            self.render_offline_card(ui, ctx, pal, &offline_serial);
        } else {
            self.render_empty_device_card(ui, pal);
        }

        ui.add_space(16.0);
        ui.separator();
        ui.add_space(12.0);

        self.render_ios_section(ui, ctx, pal, session_snap);

        ui.add_space(16.0);
        ui.separator();
        ui.add_space(12.0);

        self.render_wireless_section(ui, ctx, pal);
    }

    fn render_ios_section(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        pal: &Palette,
        session_snap: &SessionSnapshot,
    ) {
        if self.ios_devices.is_empty() && !self.session.is_ios() {
            return;
        }
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("iPhone (USB)")
                    .size(14.0)
                    .strong()
                    .color(pal.text_primary),
            );
            if self.session.is_ios() {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .small_button("Use Android")
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        self.switch_back_to_android();
                    }
                });
            }
        });
        ui.add_space(6.0);
        if ui
            .checkbox(&mut self.ios_auto_reconnect, "Auto-reconnect")
            .on_hover_text(
                "Automatically restore iPhone mirroring when the cable is plugged back in (never triggered after manual Stop)",
            )
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .changed()
            && !self.ios_auto_reconnect
        {
            self.ios_reconnect_after = None;
        }
        ui.add_space(4.0);

        let devices = self.ios_devices.clone();
        if devices.is_empty() {
            card_frame(pal, pal.status_err, 10).show(ui, |ui| {
                ui.colored_label(pal.status_err, "iPhone disconnected");
                ui.add_space(2.0);
                ui.label(
                    egui::RichText::new(
                        "Reconnect the Lightning/USB cable. Status updates automatically.",
                    )
                    .size(12.0)
                    .color(pal.text_secondary),
                );
            });
            return;
        }

        let is_streaming = matches!(session_snap.phase, SessionPhase::Active);
        let is_starting = matches!(session_snap.phase, SessionPhase::Starting(_));
        let is_error = matches!(session_snap.phase, SessionPhase::Error(_));
        for dev in devices {
            let selected = self.session.is_ios()
                && self.selected_ios_udid.as_deref() == Some(dev.udid.as_str());
            let border = if selected && is_error {
                pal.status_err
            } else if selected {
                pal.accent_focus
            } else {
                pal.border
            };
            card_frame(pal, border, 10).show(ui, |ui| {
                ui.label(
                    egui::RichText::new(&dev.name)
                        .size(13.0)
                        .strong()
                        .color(pal.text_primary),
                );
                let meta = if dev.ios_version.is_empty() {
                    format!("{} | USB", dev.product_type)
                } else {
                    format!(
                        "{} | iOS {} ({}) | USB",
                        dev.product_type, dev.ios_version, dev.build_version
                    )
                };
                ui.label(
                    egui::RichText::new(meta)
                        .size(11.5)
                        .color(pal.text_secondary),
                );
                ui.add_space(6.0);
                if selected && is_streaming {
                    ui.label(
                        egui::RichText::new("Mirroring live (Phase 2A: video-only)")
                            .size(11.5)
                            .color(pal.status_ok),
                    );
                } else if selected && is_starting {
                    ui.label(
                        egui::RichText::new("Connecting stream...")
                            .size(11.5)
                            .color(pal.status_warn),
                    );
                } else if selected && is_error {
                    let retry_note = if self.ios_auto_reconnect && !self.ios_manual_stop {
                        if self.ios_reconnect_attempts >= 5 {
                            "Auto-reconnect paused after 5 attempts — click Reconnect"
                        } else {
                            "Disconnected — auto-reconnecting..."
                        }
                    } else {
                        "Disconnected / Error — ready to reconnect"
                    };
                    ui.label(
                        egui::RichText::new(retry_note)
                            .size(11.5)
                            .color(pal.status_err),
                    );
                    ui.add_space(4.0);
                    if action_cursor(ui.add(primary_button("Reconnect", pal)), true).clicked() {
                        self.reconnect_active_device(ctx);
                    }
                } else if action_cursor(ui.add(primary_button("Mirror iPhone", pal)), true)
                    .clicked()
                {
                    self.select_ios_device(dev.udid);
                    self.start_mirroring_active_device(ctx);
                }
            });
            ui.add_space(6.0);
        }
    }

    fn render_unauthorized_card(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        pal: &Palette,
        unauth_serial: &str,
    ) {
        card_frame(pal, pal.status_warn, 12).show(ui, |ui| {
            ui.colored_label(
                pal.status_warn,
                "Authorization required on Android device",
            );
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(format!(
                    "Device {unauth_serial} is waiting for RSA approval. Tap \"Allow USB debugging\" on your Android screen, then press Check Authorization."
                ))
                .size(12.5)
                .color(pal.text_secondary),
            );
            ui.add_space(8.0);
            if ui
                .button("Check Authorization")
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                self.trigger_device_refresh(ctx.clone(), true, true);
            }
        });
    }

    fn render_offline_card(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        pal: &Palette,
        offline_serial: &str,
    ) {
        card_frame(pal, pal.status_err, 12).show(ui, |ui| {
            ui.colored_label(
                pal.status_err,
                format!("Device {offline_serial} is offline"),
            );
            ui.label(
                egui::RichText::new("Reconnect the USB cable or re-scan nearby Wi-Fi devices.")
                    .size(12.5)
                    .color(pal.text_secondary),
            );
            ui.add_space(6.0);
            if ui
                .button("Reconnect Scan")
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                self.trigger_device_refresh(ctx.clone(), true, true);
            }
        });
    }

    fn render_empty_device_card(&self, ui: &mut egui::Ui, pal: &Palette) {
        card_frame(pal, pal.border, 12).show(ui, |ui| {
            ui.label(
                egui::RichText::new("No Android device detected")
                    .strong()
                    .color(pal.text_primary),
            );
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(
                    "1. Plug in via USB (with USB Debugging enabled) to mirror or unlock 1-click Wi-Fi.\n2. Or enable Wireless Debugging on Android 11+ to appear in Wireless & Bluetooth Links below without entering any IP.",
                )
                .size(12.5)
                .color(pal.text_secondary),
            );
            if self.scanning_devices {
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new("Scanning USB and Wi-Fi devices...")
                        .size(12.0)
                        .color(pal.accent_focus),
                );
            }
        });
    }

    fn render_active_device_card(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        pal: &Palette,
        dev: &AndroidDeviceInfo,
        session_snap: &SessionSnapshot,
    ) {
        if self.discovery.extra_device_count > 0 {
            ui.colored_label(
                pal.status_warn,
                "Multiple phones attached. Achlys Sync mirrors 1 active device per session.",
            );
            let groups = self.discovery.logical_devices.clone();
            egui::ComboBox::from_label("Active phone")
                .selected_text(&dev.name)
                .show_ui(ui, |ui| {
                    for grp in groups {
                        let hw = grp.hardware_serial.clone();
                        let label = grp.display_label();
                        if ui
                            .selectable_value(&mut self.selected_hw_serial, Some(hw), label)
                            .changed()
                        {
                            self.trigger_device_refresh(ctx.clone(), true, true);
                        }
                    }
                });
            ui.add_space(6.0);
        }

        card_frame(pal, pal.border, 12).show(ui, |ui| {
            render_device_specs_grid(ui, pal, dev, session_snap);
            ui.add_space(10.0);
            self.render_device_link_controls(ui, ctx, pal, dev, session_snap);
        });
    }

    fn render_device_link_controls(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        pal: &Palette,
        dev: &AndroidDeviceInfo,
        session_snap: &SessionSnapshot,
    ) {
        let busy = self.wifi_busy.is_some();
        let is_streaming = matches!(session_snap.phase, SessionPhase::Active);

        if dev.has_dual_transport() {
            let link_header = if dev.has_concurrent_offload_pair() {
                if self.settings.multi_link_offload {
                    "Tri-Link / Dual-Link Offload (USB Video + Wi-Fi Audio)"
                } else {
                    "Multi-Link Ready (Switch Live or Enable Offload in Settings)"
                }
            } else {
                "Multi-Link Standby (Switch Live)"
            };
            ui.label(
                egui::RichText::new(link_header)
                    .size(12.0)
                    .strong()
                    .color(pal.accent_focus),
            );
            ui.add_space(4.0);

            let active_type = if is_streaming {
                session_snap.metrics.transport_type
            } else {
                TransportKind::from(dev.connection_type)
            };

            let link_choices = [
                (
                    dev.usb_serial.as_deref(),
                    TransportKind::Usb,
                    PreferredTransport::AutoFastestFirst,
                    "Use USB",
                    dev.usb_rtt_ms,
                ),
                (
                    dev.wifi_serial.as_deref(),
                    TransportKind::Wifi,
                    PreferredTransport::WifiFirst,
                    "Use Wi-Fi",
                    dev.wifi_rtt_ms,
                ),
                (
                    dev.bt_pan_serial.as_deref(),
                    TransportKind::BluetoothPan,
                    PreferredTransport::BluetoothPanFirst,
                    "Use BT PAN",
                    dev.bt_pan_rtt_ms,
                ),
            ];

            ui.horizontal_wrapped(|ui| {
                for (serial_opt, kind, prio, label, rtt) in link_choices {
                    let Some(target_serial) = serial_opt else {
                        continue;
                    };
                    if ui
                        .selectable_label(active_type == kind, fmt_link_rtt(label, rtt))
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        self.settings.transport_priority = prio;
                        self.persist_settings();
                        if is_streaming {
                            self.session.switch_transport(target_serial.to_string());
                        } else {
                            self.trigger_device_refresh(ctx.clone(), true, true);
                        }
                    }
                }

                if let Some(ref usb) = dev.usb_serial {
                    if dev.wifi_serial.is_none() || dev.bt_pan_serial.is_none() {
                        let resp = action_cursor(
                            ui.add_enabled(!busy, egui::Button::new("Scan Wi-Fi + BT")),
                            !busy,
                        );
                        if resp.clicked() {
                            self.trigger_enable_all_links_from_usb(usb.clone(), ctx.clone());
                        }
                    }
                }
                if let Some(ref wifi) = dev.wifi_serial {
                    let resp = action_cursor(
                        ui.add_enabled(!busy, egui::Button::new("Drop Wi-Fi")),
                        !busy,
                    );
                    if resp.clicked() {
                        self.trigger_wifi_disconnect(wifi.clone(), ctx.clone());
                    }
                }
                if let Some(ref bt) = dev.bt_pan_serial {
                    let resp =
                        action_cursor(ui.add_enabled(!busy, egui::Button::new("Drop BT")), !busy);
                    if resp.clicked() {
                        self.trigger_wifi_disconnect(bt.clone(), ctx.clone());
                    }
                }
            });
        } else if let Some(ref usb) = dev.usb_serial {
            let resp = action_cursor(
                ui.add_enabled(!busy, primary_button("Combine USB + Wi-Fi (+BT)", pal))
                    .on_hover_text(
                        "Enables wireless ADB and probes Bluetooth PAN over this USB cable so Video+Control run on USB while Audio offloads to Wi-Fi.",
                    ),
                !busy,
            );
            if resp.clicked() {
                self.trigger_enable_all_links_from_usb(usb.clone(), ctx.clone());
            }
        } else if let Some(wireless) = dev.wifi_serial.as_ref().or(dev.bt_pan_serial.as_ref()) {
            ui.horizontal(|ui| {
                let resp = action_cursor(
                    ui.add_enabled(!busy, egui::Button::new("Disconnect Wireless")),
                    !busy,
                );
                if resp.clicked() {
                    self.trigger_wifi_disconnect(wireless.clone(), ctx.clone());
                }
            });
        }
    }

    fn render_wireless_section(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, pal: &Palette) {
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("Wireless & Bluetooth Links")
                    .size(14.0)
                    .strong()
                    .color(pal.text_primary),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let scan_label = if self.manual_scanning {
                    "Scanning..."
                } else {
                    "Scan Links"
                };
                let scan_enabled = !self.manual_scanning;
                let resp = action_cursor(
                    ui.add_enabled(scan_enabled, egui::Button::new(scan_label)),
                    scan_enabled,
                );
                if resp.clicked() {
                    self.trigger_device_refresh(ctx.clone(), true, true);
                }
            });
        });
        ui.add_space(4.0);
        ui.label(
            egui::RichText::new(
                "Nearby Android devices with Wireless Debugging or USB-activated Wi-Fi appear automatically below.",
            )
            .size(12.0)
            .color(pal.text_secondary),
        );
        ui.add_space(8.0);

        let busy = self.wifi_busy.is_some();
        let services = self.discovery.mdns_services.clone();

        if !services.is_empty() {
            for svc in &services {
                self.render_mdns_service_card(ui, ctx, pal, svc, busy);
                ui.add_space(6.0);
            }
        } else {
            card_frame(pal, pal.border, 10).show(ui, |ui| {
                let msg = if self.discovery.mdns_available {
                    "No unpaired/idle Wireless Debugging phones broadcasting right now.\nPlug in via USB and click \"Combine USB + Wi-Fi (+BT)\", or open Developer options > Wireless debugging on your phone."
                } else {
                    "Wireless auto-discovery is starting up.\nPlug in via USB once to click \"Combine USB + Wi-Fi (+BT)\", or click Scan Links after enabling Wireless debugging."
                };
                ui.label(
                    egui::RichText::new(msg)
                        .size(12.0)
                        .color(pal.text_secondary),
                );
            });
        }

        let no_wifi_currently = self
            .discovery
            .active_device
            .as_ref()
            .is_none_or(|d| d.wifi_serial.is_none());
        if no_wifi_currently {
            if let Some((host, port)) = self.remembered_wifi_endpoint.clone() {
                ui.add_space(6.0);
                let resp = action_cursor(
                    ui.add_enabled(!busy, egui::Button::new("Reconnect Last Wi-Fi Link")),
                    !busy,
                );
                if resp.clicked() {
                    self.trigger_reconnect_remembered_wifi(host, port, ctx.clone());
                }
            }
        }

        ui.add_space(10.0);
        self.render_bluetooth_card(ui, pal);

        if let Some(ref msg) = self.wifi_busy {
            ui.add_space(8.0);
            ui.colored_label(pal.accent_focus, msg);
        }
        if let Some((ok, ref msg)) = self.wifi_feedback {
            ui.add_space(8.0);
            let col = if ok { pal.status_ok } else { pal.status_err };
            ui.colored_label(col, msg);
        }
    }

    fn render_mdns_service_card(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        pal: &Palette,
        svc: &MdnsAdbService,
        busy: bool,
    ) {
        card_frame(pal, pal.border, 10).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(
                        egui::RichText::new(svc.friendly_name())
                            .size(13.0)
                            .strong()
                            .color(pal.text_primary),
                    );
                    ui.label(
                        egui::RichText::new(svc.kind.label())
                            .size(11.5)
                            .color(pal.text_secondary),
                    );
                });

                ui.with_layout(
                    egui::Layout::right_to_left(egui::Align::Center),
                    |ui| match svc.kind {
                        MdnsServiceKind::TlsConnect | MdnsServiceKind::TcpLegacy => {
                            let resp = action_cursor(
                                ui.add_enabled(!busy, primary_button("Connect", pal)),
                                !busy,
                            );
                            if resp.clicked() {
                                self.trigger_connect_mdns(svc.clone(), ctx.clone());
                            }
                        }
                        MdnsServiceKind::TlsPairing => {
                            let is_selected = self.selected_pairing_service.as_deref()
                                == Some(svc.service_name.as_str());
                            let label = if is_selected { "Cancel" } else { "Pair" };
                            let resp = action_cursor(
                                ui.add_enabled(!busy, egui::Button::new(label)),
                                !busy,
                            );
                            if resp.clicked() {
                                zeroize_string(&mut self.pair_code);
                                self.selected_pairing_service = if is_selected {
                                    None
                                } else {
                                    Some(svc.service_name.clone())
                                };
                            }
                        }
                    },
                );
            });

            if svc.kind == MdnsServiceKind::TlsPairing
                && self.selected_pairing_service.as_deref() == Some(svc.service_name.as_str())
            {
                ui.add_space(8.0);
                ui.separator();
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(
                        "Enter 6-Digit Pairing Code shown on your phone (no IP needed)",
                    )
                    .size(12.0)
                    .color(pal.text_secondary),
                );
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let edit = egui::TextEdit::singleline(&mut self.pair_code)
                        .password(true)
                        .hint_text("6 digits")
                        .desired_width(130.0);
                    let resp = ui.add(edit);
                    let submitted_enter =
                        resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));

                    let btn_resp = action_cursor(
                        ui.add_enabled(!busy, primary_button("Pair & Connect", pal)),
                        !busy,
                    );
                    if (btn_resp.clicked() || submitted_enter) && !busy {
                        self.trigger_pair_mdns(svc.clone(), ctx.clone());
                    }
                });
            }
        });
    }

    fn render_bluetooth_card(&self, ui: &mut egui::Ui, pal: &Palette) {
        card_frame(pal, pal.border, 10).show(ui, |ui| {
            let radio_status = if self.discovery.bluetooth_has_radio {
                "Bluetooth Radio Active"
            } else {
                "No Bluetooth Radio Detected"
            };
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("Bluetooth (Paired Phone & PAN)")
                        .size(12.5)
                        .strong()
                        .color(pal.text_primary),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let col = if self.discovery.bluetooth_has_radio {
                        pal.status_ok
                    } else {
                        pal.text_secondary
                    };
                    ui.label(egui::RichText::new(radio_status).size(11.0).color(col));
                });
            });
            ui.add_space(4.0);
            if self.discovery.bluetooth_devices.is_empty() {
                ui.label(
                    egui::RichText::new(
                        "No paired Bluetooth devices found on Windows. Pair your phone and enable Bluetooth Tethering on Android for routerless BT PAN ADB backup.",
                    )
                    .size(11.5)
                    .color(pal.text_secondary),
                );
            } else {
                for bt in self.discovery.bluetooth_devices.iter().take(4) {
                    ui.horizontal(|ui| {
                        let (state_text, state_col) = if bt.connected {
                            ("Connected", pal.status_ok)
                        } else if bt.authenticated {
                            ("Paired", pal.text_secondary)
                        } else {
                            ("Unpaired", pal.status_warn)
                        };
                        let kind = if bt.is_phone { " [Phone]" } else { "" };
                        ui.label(
                            egui::RichText::new(format!("{}{}", bt.name, kind))
                                .size(12.0)
                                .color(pal.text_primary),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(egui::RichText::new(state_text).size(11.0).color(state_col));
                        });
                    });
                }
                ui.add_space(2.0);
                ui.label(
                    egui::RichText::new(
                        "Enable Bluetooth Tethering on phone to add BT PAN alongside USB + Wi-Fi offload.",
                    )
                    .size(11.0)
                    .color(pal.text_secondary),
                );
            }
        });
    }
}

fn render_device_specs_grid(
    ui: &mut egui::Ui,
    pal: &Palette,
    dev: &AndroidDeviceInfo,
    session_snap: &SessionSnapshot,
) {
    egui::Grid::new("device_info_grid")
        .num_columns(2)
        .spacing([12.0, 6.0])
        .show(ui, |ui| {
            let (status_display, status_color) = match &session_snap.phase {
                SessionPhase::Active => ("Mirroring active", pal.status_ok),
                SessionPhase::Starting(_) => ("Connecting stream", pal.status_warn),
                SessionPhase::Stopping => ("Stopping", pal.status_warn),
                SessionPhase::Error(_) => ("Disconnected / Error", pal.status_err),
                SessionPhase::Idle => (dev.auth_state.status_label(), pal.status_ok),
            };

            let transport_display: String = if matches!(session_snap.phase, SessionPhase::Active) {
                if session_snap.metrics.multi_link_active {
                    "Dual-Link (USB Video + Wi-Fi Audio)".into()
                } else if dev.has_dual_transport() {
                    format!(
                        "{} ({} active)",
                        dev.transport_label(),
                        session_snap.metrics.transport_type.label()
                    )
                } else {
                    session_snap.metrics.transport_type.label().into()
                }
            } else {
                dev.transport_label()
            };

            let res_label = dev.resolution_label();
            let rows = [
                ("Device Name", dev.name.as_str()),
                ("Device Model", dev.model.as_str()),
                ("Android Version", dev.android_version.as_str()),
                ("Transport", transport_display.as_str()),
                ("Resolution", res_label.as_str()),
            ];
            for (label, value) in rows {
                ui.label(
                    egui::RichText::new(label)
                        .size(12.5)
                        .color(pal.text_secondary),
                );
                ui.label(
                    egui::RichText::new(value)
                        .size(12.5)
                        .strong()
                        .color(pal.text_primary),
                );
                ui.end_row();
            }

            ui.label(
                egui::RichText::new("Status")
                    .size(12.5)
                    .color(pal.text_secondary),
            );
            ui.label(
                egui::RichText::new(status_display)
                    .size(12.5)
                    .strong()
                    .color(status_color),
            );
            ui.end_row();
        });
}

fn fmt_link_rtt(label: &str, rtt_ms: Option<f32>) -> String {
    match rtt_ms {
        Some(ms) => format!("{label} ({ms:.1} ms)"),
        None => label.to_string(),
    }
}
