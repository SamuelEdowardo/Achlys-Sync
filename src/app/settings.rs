use super::theme::{panel_card_frame, Palette};
use super::{AchlysSyncApp, ActiveView};
use crate::adb::PreferredTransport;
use crate::audio::list_output_devices;
use crate::state::backend::{SessionPhase, SessionSnapshot};
use crate::state::{
    AudioBufferMode, BitrateMode, CaptureOrientationMode, ConnectionPreference, HwDecodeMode,
    QualityPreset, ResolutionPreset, ThemeMode, VideoCodecMode,
};
use eframe::egui;

#[derive(Default)]
struct SettingsEditOutcome {
    dirty: bool,
    live_audio_changed: bool,
    refresh_devices: bool,
}

impl AchlysSyncApp {
    pub(super) fn render_settings_panel(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        pal: &Palette,
        session_snap: &SessionSnapshot,
    ) {
        ui.set_max_width(640.0);
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("Achlys Sync Settings")
                    .size(18.0)
                    .strong()
                    .color(pal.text_primary),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .button("Close (Esc)")
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    self.active_view = ActiveView::Dashboard;
                }
            });
        });
        ui.add_space(6.0);

        let is_streaming = matches!(
            session_snap.phase,
            SessionPhase::Active | SessionPhase::Starting(_)
        );
        if is_streaming {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(
                    pal.status_warn,
                    "Video/codec/offload changes take effect on stream restart.",
                );
                if ui
                    .button("Apply & Restart Stream")
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    self.persist_settings();
                    self.session.reload_settings(self.settings.clone());
                }
            });
            ui.add_space(6.0);
        }

        let mut outcome = SettingsEditOutcome::default();

        egui::ScrollArea::vertical().show(ui, |ui| {
            panel_card_frame(pal, pal.border, 1.0, 16).show(ui, |ui| {
                egui::Grid::new("settings_grid")
                    .num_columns(2)
                    .spacing([20.0, 12.0])
                    .show(ui, |ui| {
                        self.render_video_settings_rows(ui, pal, &mut outcome);
                        self.render_audio_settings_rows(ui, &mut outcome);
                        self.render_network_and_behavior_rows(ui, &mut outcome);
                    });
            });

            if outcome.refresh_devices {
                self.trigger_device_refresh(ctx.clone(), true, true);
            }
            if outcome.dirty {
                self.persist_settings();
                if outcome.live_audio_changed && is_streaming {
                    self.session.reload_settings(self.settings.clone());
                }
                self.apply_theme(ctx);
                self.apply_always_on_top(ctx);
            }

            ui.add_space(16.0);
            ui.label(
                egui::RichText::new(
                    "Achlys Sync runs 100% offline. No telemetry, cloud sync, or pairing credentials are stored or sent externally.",
                )
                .size(12.0)
                .color(pal.text_secondary),
            );
        });
    }

    fn render_video_settings_rows(
        &mut self,
        ui: &mut egui::Ui,
        pal: &Palette,
        outcome: &mut SettingsEditOutcome,
    ) {
        ui.label("Performance Profile");
        ui.vertical(|ui| {
            egui::ComboBox::from_id_salt("quality_preset_combo")
                .selected_text(self.settings.quality_preset.label())
                .show_ui(ui, |ui| {
                    for preset in [
                        QualityPreset::Eco30,
                        QualityPreset::Balanced60,
                        QualityPreset::Sharp60,
                        QualityPreset::Pro120,
                        QualityPreset::Custom,
                    ] {
                        if ui
                            .selectable_label(
                                self.settings.quality_preset == preset,
                                format!("{} - {}", preset.label(), preset.summary()),
                            )
                            .clicked()
                        {
                            self.settings.apply_preset(preset);
                            self.draft_bitrate_mbps = match self.settings.bitrate {
                                BitrateMode::Automatic => 8,
                                BitrateMode::ManualMbps(m) => m,
                            };
                            outcome.dirty = true;
                        }
                    }
                });
            if self.settings.fps > 60 {
                ui.label(
                    egui::RichText::new(
                        "Note: 120 FPS requires a 120Hz+ phone panel and 120Hz+ PC monitor; some phones lock to 60Hz while the physical screen is turned off.",
                    )
                    .size(11.5)
                    .color(pal.text_secondary),
                );
            }
        });
        ui.end_row();

        ui.label("Resolution");
        egui::ComboBox::from_id_salt("res_combo")
            .selected_text(self.settings.resolution.label())
            .show_ui(ui, |ui| {
                for preset in [
                    ResolutionPreset::Native,
                    ResolutionPreset::Max1080p,
                    ResolutionPreset::Max720p,
                ] {
                    if ui
                        .selectable_value(&mut self.settings.resolution, preset, preset.label())
                        .changed()
                    {
                        self.settings.quality_preset = QualityPreset::Custom;
                        outcome.dirty = true;
                    }
                }
            });
        ui.end_row();

        ui.label("Target FPS");
        if ui
            .add(
                egui::DragValue::new(&mut self.settings.fps)
                    .range(1..=240)
                    .suffix(" FPS"),
            )
            .changed()
        {
            self.settings.quality_preset = QualityPreset::Custom;
            outcome.dirty = true;
        }
        ui.end_row();

        ui.label("Bitrate");
        ui.horizontal(|ui| {
            let mut is_auto = matches!(self.settings.bitrate, BitrateMode::Automatic);
            if ui.checkbox(&mut is_auto, "Automatic (8 Mbps)").changed() {
                self.settings.bitrate = if is_auto {
                    BitrateMode::Automatic
                } else {
                    BitrateMode::ManualMbps(self.draft_bitrate_mbps.clamp(2, 50))
                };
                self.settings.quality_preset = QualityPreset::Custom;
                outcome.dirty = true;
            }
            if !is_auto
                && ui
                    .add(
                        egui::DragValue::new(&mut self.draft_bitrate_mbps)
                            .range(2..=50)
                            .suffix(" Mbps"),
                    )
                    .changed()
            {
                self.settings.bitrate = BitrateMode::ManualMbps(self.draft_bitrate_mbps);
                self.settings.quality_preset = QualityPreset::Custom;
                outcome.dirty = true;
            }
        });
        ui.end_row();

        ui.label("Video Codec");
        egui::ComboBox::from_id_salt("video_codec_combo")
            .selected_text(self.settings.video_codec.label())
            .show_ui(ui, |ui| {
                for codec in [VideoCodecMode::H264, VideoCodecMode::H265] {
                    outcome.dirty |= ui
                        .selectable_value(&mut self.settings.video_codec, codec, codec.label())
                        .changed();
                }
            });
        ui.end_row();

        ui.label("Capture Orientation");
        egui::ComboBox::from_id_salt("capture_orient_combo")
            .selected_text(self.settings.capture_orientation.label())
            .show_ui(ui, |ui| {
                for mode in [
                    CaptureOrientationMode::Unlocked,
                    CaptureOrientationMode::LockCurrent,
                    CaptureOrientationMode::LockLandscape,
                    CaptureOrientationMode::LockPortrait,
                ] {
                    outcome.dirty |= ui
                        .selectable_value(
                            &mut self.settings.capture_orientation,
                            mode,
                            mode.label(),
                        )
                        .changed();
                }
            });
        ui.end_row();
    }

    fn render_audio_settings_rows(&mut self, ui: &mut egui::Ui, outcome: &mut SettingsEditOutcome) {
        ui.label("Audio Forwarding");
        ui.vertical(|ui| {
            if ui
                .checkbox(
                    &mut self.settings.audio_enabled,
                    "Enable Android audio stream (Android 11+)",
                )
                .changed()
            {
                outcome.dirty = true;
                outcome.live_audio_changed = true;
            }
            if ui
                .add_enabled(
                    self.settings.audio_enabled,
                    egui::Checkbox::new(
                        &mut self.settings.audio_dup,
                        "Also keep audio on phone speaker (Android 13+)",
                    ),
                )
                .changed()
            {
                outcome.dirty = true;
                outcome.live_audio_changed = true;
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label("iOS Audio Routing:");
                egui::ComboBox::from_id_salt("ios_audio_routing_settings")
                    .selected_text(self.settings.ios_audio_routing.label())
                    .width(240.0)
                    .show_ui(ui, |ui| {
                        for route in [
                            crate::state::IosAudioRouting::PcOnly,
                            crate::state::IosAudioRouting::PcAndPhone,
                            crate::state::IosAudioRouting::PhoneOnly,
                        ] {
                            let resp = ui.selectable_value(
                                &mut self.settings.ios_audio_routing,
                                route,
                                route.label(),
                            );
                            let resp =
                                if matches!(route, crate::state::IosAudioRouting::PcOnly) {
                                    resp.on_hover_text(
                                        "Menurunkan speaker iPhone ke 0 via HID (audio PC tetap penuh). Saat Stop / ganti mode, volume dinaikkan kembali ke ~50% karena iOS tidak mengizinkan pembacaan volume asal.",
                                    )
                                } else {
                                    resp
                                };
                            if resp.changed() {
                                outcome.dirty = true;
                                outcome.live_audio_changed = true;
                            }
                        }
                    });
            });
            ui.add_enabled_ui(self.settings.audio_enabled, |ui| {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let selected_label = self
                        .settings
                        .audio_output_device
                        .as_deref()
                        .unwrap_or("System Default (Windows)");
                    egui::ComboBox::from_id_salt("audio_output_dev_combo")
                        .selected_text(selected_label)
                        .width(260.0)
                        .show_ui(ui, |ui| {
                            if ui
                                .selectable_value(
                                    &mut self.settings.audio_output_device,
                                    None,
                                    "System Default (Windows)",
                                )
                                .changed()
                            {
                                outcome.dirty = true;
                                outcome.live_audio_changed = true;
                            }
                            for name in self.audio_output_devices.clone() {
                                if ui
                                    .selectable_value(
                                        &mut self.settings.audio_output_device,
                                        Some(name.clone()),
                                        name,
                                    )
                                    .changed()
                                {
                                    outcome.dirty = true;
                                    outcome.live_audio_changed = true;
                                }
                            }
                        });
                    if ui
                        .button("Refresh")
                        .on_hover_text("Scan Windows audio output devices")
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        self.audio_output_devices = list_output_devices();
                    }
                });
                ui.add_space(4.0);
                egui::ComboBox::from_id_salt("audio_buf_combo")
                    .selected_text(self.settings.audio_buffer_mode.label())
                    .show_ui(ui, |ui| {
                        for mode in [
                            AudioBufferMode::Auto,
                            AudioBufferMode::LowLatency,
                            AudioBufferMode::Stable,
                        ] {
                            if ui
                                .selectable_value(
                                    &mut self.settings.audio_buffer_mode,
                                    mode,
                                    mode.label(),
                                )
                                .changed()
                            {
                                outcome.dirty = true;
                                outcome.live_audio_changed = true;
                            }
                        }
                    });
            });
        });
        ui.end_row();
    }

    fn render_network_and_behavior_rows(
        &mut self,
        ui: &mut egui::Ui,
        outcome: &mut SettingsEditOutcome,
    ) {
        ui.label("Connection Preference");
        egui::ComboBox::from_id_salt("conn_pref_combo")
            .selected_text(self.settings.connection_preference.label())
            .show_ui(ui, |ui| {
                for pref in [
                    ConnectionPreference::Any,
                    ConnectionPreference::UsbOnly,
                    ConnectionPreference::WifiOnly,
                ] {
                    if ui
                        .selectable_value(
                            &mut self.settings.connection_preference,
                            pref,
                            pref.label(),
                        )
                        .changed()
                    {
                        outcome.dirty = true;
                        outcome.refresh_devices = true;
                    }
                }
            });
        ui.end_row();

        ui.label("Multi-Link Offload");
        outcome.dirty |= ui
            .checkbox(
                &mut self.settings.multi_link_offload,
                "Send Audio over Wi-Fi concurrently while Video+Control run on USB",
            )
            .changed();
        ui.end_row();

        ui.label("Transport Priority");
        egui::ComboBox::from_id_salt("transport_priority_combo")
            .selected_text(self.settings.transport_priority.label())
            .show_ui(ui, |ui| {
                for prio in [
                    PreferredTransport::AutoFastestFirst,
                    PreferredTransport::WifiFirst,
                    PreferredTransport::BluetoothPanFirst,
                ] {
                    if ui
                        .selectable_value(&mut self.settings.transport_priority, prio, prio.label())
                        .changed()
                    {
                        outcome.dirty = true;
                        outcome.refresh_devices = true;
                    }
                }
            });
        ui.end_row();

        ui.label("Link Failover");
        outcome.dirty |= ui
            .checkbox(
                &mut self.settings.hybrid_failover,
                "Auto-switch to Wi-Fi / BT PAN if primary link disconnects mid-session",
            )
            .changed();
        ui.end_row();

        ui.label("Show Touches");
        outcome.dirty |= ui
            .checkbox(
                &mut self.settings.show_touches,
                "Show tap dots on Android screen while interacting (tutorial mode)",
            )
            .changed();
        ui.end_row();

        ui.label("Hardware Decoding");
        egui::ComboBox::from_id_salt("hwdec_combo")
            .selected_text(self.settings.hw_decode.label())
            .show_ui(ui, |ui| {
                for mode in [HwDecodeMode::Automatic, HwDecodeMode::SoftwareOnly] {
                    outcome.dirty |= ui
                        .selectable_value(&mut self.settings.hw_decode, mode, mode.label())
                        .changed();
                }
            });
        ui.end_row();

        ui.label("Behavior & Window");
        ui.vertical(|ui| {
            outcome.dirty |= ui
                .checkbox(
                    &mut self.settings.start_on_connect,
                    "Automatically start mirroring when an authorized device connects",
                )
                .changed();
            outcome.dirty |= ui
                .checkbox(
                    &mut self.settings.always_on_top,
                    "Keep Achlys Sync window Always on Top (Ctrl+Shift+T)",
                )
                .changed();
            outcome.dirty |= ui
                .checkbox(
                    &mut self.settings.stop_adb_on_exit,
                    "Stop background adb.exe process when exiting Achlys Sync",
                )
                .changed();
        });
        ui.end_row();

        ui.label("Appearance");
        ui.horizontal(|ui| {
            outcome.dirty |= ui
                .selectable_value(&mut self.settings.theme, ThemeMode::Dark, "Dark")
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .changed();
            outcome.dirty |= ui
                .selectable_value(&mut self.settings.theme, ThemeMode::Light, "Light")
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .changed();
        });
        ui.end_row();
    }
}
